import SwiftUI
import SenateCore

/// What the window shows while the daemon cannot be reached: why, that the
/// app keeps trying on its own, how to start the daemon, and a way to try
/// now. The app starts it only when asked: from its own binaries, when
/// nobody has set Senate up here (or the app did, and it stopped).
struct OfflineView: View {
    let store: CoreStore
    var managed: ManagedDaemon = .forApp()
    @State private var installing = false
    @State private var installError: String?

    static let startCommand = "senate setup service install --yes"

    var body: some View {
        if let offer = managed.offer(homeInUse: store.senateHome) {
            onboarding(offer)
        } else {
            manual
        }
    }

    /// One click: install (or start again) the daemon Senate.app carries.
    private func onboarding(_ offer: ManagedDaemon.Offer) -> some View {
        CenteredPage(width: 520) {
          VStack(spacing: Theme.Space.xl) {
            VStack(spacing: Theme.Space.s) {
                Text(verbatim: L(offer == .install ? "managed.install_title" : "managed.start_title"))
                    .font(Theme.Fonts.display)
                    .foregroundStyle(Theme.onSurface)
                    .accessibilityAddTraits(.isHeader)
                Text(verbatim: L(offer == .install ? "managed.install_detail" : "managed.start_detail"))
                    .font(Theme.Fonts.text)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .fixedSize(horizontal: false, vertical: true)
                if let installError {
                    Text(verbatim: installError)
                        .font(Theme.Fonts.row)
                        .foregroundStyle(.red)
                        .textSelection(.enabled)
                        .lineLimit(8)
                }
            }
            .multilineTextAlignment(.center)
            HStack(spacing: Theme.Space.s) {
                if installing {
                    ProgressView().controlSize(.small)
                    Text(verbatim: L("managed.installing"))
                        .font(Theme.Fonts.row)
                        .foregroundStyle(Theme.onSurfaceVariant)
                } else {
                    Button(L(offer == .install ? "managed.install" : "managed.start")) { install() }
                        .buttonStyle(.borderedProminent)
                        .tint(Theme.primaryFill)
                        .accessibilityIdentifier("managed-install")
                    Button(L("offline.retry")) { store.reconnect() }
                        .buttonStyle(.bordered)
                }
            }
          }
        }
    }

    private func install() {
        installing = true
        installError = nil
        Task {
            do {
                try await store.installManagedDaemon(managed)
            } catch {
                installError = error.localizedDescription
            }
            installing = false
        }
    }

    private var manual: some View {
        CenteredPage(width: 520) {
          VStack(spacing: Theme.Space.xl) {
            VStack(spacing: Theme.Space.s) {
                Text(verbatim: L("offline.title"))
                    .font(Theme.Fonts.display)
                    .foregroundStyle(Theme.onSurface)
                    .accessibilityAddTraits(.isHeader)
                if let reason = store.state.offlineReason {
                    Text(verbatim: reason)
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurface)
                        .textSelection(.enabled)
                }
                Text(verbatim: L("offline.retrying"))
                    .font(Theme.Fonts.text)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
            .multilineTextAlignment(.center)
            VStack(alignment: .leading, spacing: Theme.Space.s) {
                Text(verbatim: L("offline.start_hint"))
                    .font(Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: Theme.Space.s) {
                    CodeBlock(text: Self.startCommand)
                    CopyButton(text: Self.startCommand, label: L("offline.copy"), side: 28)
                        .buttonStyle(.bordered)
                }
            }
            .card()
            Button(L("offline.retry")) { store.reconnect() }
                .buttonStyle(.borderedProminent)
                .tint(Theme.primaryFill)
          }
        }
    }
}

/// The core could not start at all (a bad Senate home): nothing works until
/// it does.
struct SetupProblemView: View {
    let store: CoreStore
    let message: String

    var body: some View {
        CenteredPage(width: 520) {
          VStack(spacing: Theme.Space.xl) {
            VStack(spacing: Theme.Space.s) {
                Text(verbatim: L("setup.title"))
                    .font(Theme.Fonts.display)
                    .foregroundStyle(Theme.onSurface)
                    .accessibilityAddTraits(.isHeader)
                Text(verbatim: message)
                    .font(Theme.Fonts.text)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .textSelection(.enabled)
            }
            .multilineTextAlignment(.center)
            HStack(spacing: Theme.Space.s) {
                Button(L("setup.retry")) { store.connect() }
                    .buttonStyle(.borderedProminent)
                    .tint(Theme.primaryFill)
                SettingsLink { Text(verbatim: L("setup.settings")) }
                    .buttonStyle(.bordered)
            }
          }
        }
    }
}
