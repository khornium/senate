import SenateCore
import SwiftUI

/// Dedicated Secretary tab: shows the default Secretary session conversation
/// and composer directly once running, or its status and prompt to start it.
struct SecretaryPage: View {
    @Environment(CoreStore.self) private var store
    var showsProfileButton = true

    var body: some View {
        Group {
            if let state = store.state, state.online {
                if store.secretary?.state == .running, let line = store.secretarySession, !store.secretaryStarting {
                    SessionDetailBody(
                        sessionId: line.sessionId,
                        titleOverride: String(localized: "Secretary"),
                        showsProfileButton: showsProfileButton
                    )
                } else {
                    SecretaryIntroView(showsProfileButton: showsProfileButton)
                }
            } else {
                OfflineNotice()
                    .toolbar {
                        if showsProfileButton {
                            ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
                        }
                    }
            }
        }
        .task { await store.refreshSecretary() }
    }
}

private struct SecretaryIntroView: View {
    @Environment(CoreStore.self) private var store
    let showsProfileButton: Bool

    private var secretaryState: SecretaryState? { store.secretary?.state }
    private var canCompose: Bool {
        secretaryState != .stopped && secretaryState != .elsewhere
    }

    var body: some View {
        @Bindable var store = store
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if store.secretaryStarting {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(String(localized: "Starting your secretary…"))
                            .foregroundStyle(.secondary)
                    }
                } else if let state = secretaryState {
                    Text(explanation(for: state))
                        .font(.body)
                        .foregroundStyle(.secondary)
                } else {
                    ProgressView()
                }

                if let error = store.secretaryError {
                    Text(error)
                        .font(.callout)
                        .foregroundStyle(Theme.danger)
                        .textSelection(.enabled)
                }

                if secretaryState == .stopped {
                    Button {
                        Task { await store.restoreSecretary() }
                    } label: {
                        Label(String(localized: "Restore"), systemImage: "arrow.counterclockwise")
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!store.canControl || store.busy.contains("session:\(store.secretaryCommittee)::\(store.secretaryAlias)"))
                } else if secretaryState == .notRecorded, !store.canSpeak {
                    Label(
                        String(localized: "Starting the secretary requires the Speaker grant (--app-speaker)."),
                        systemImage: "lock.fill"
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding()
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if canCompose {
                ComposerDock {
                    if store.secretarySession == nil, let person = store.state?.person {
                        Text(String(localized: "As \(person), in \(store.secretaryCommittee); your first message starts it"))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .padding(.horizontal, 8)
                    }
                } card: {
                    ComposerCard(
                        text: $store.secretaryDraft,
                        placeholder: String(localized: "What are you working on?"),
                        enabled: store.canControl && (!needsSpeakerToStart || store.canSpeak),
                        caption: store.secretaryStarting ? String(localized: "Starting…") : nil
                    ) {
                        await store.askSecretary()
                    }
                }
            }
        }
        .navigationTitle(String(localized: "Secretary"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if showsProfileButton {
                ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
            }
        }
    }

    private var needsSpeakerToStart: Bool {
        store.secretary?.state != .running
            && store.secretarySession?.hosted?.paused != true
            && store.secretarySession?.hosted?.hibernated != true
    }

    private func explanation(for state: SecretaryState) -> String {
        switch state {
        case .notRecorded:
            String(localized: "Your secretary isn't running yet. Tell it what you're working on and it starts: it opens a committee for each project, gives each chair a brief, and follows up through the chairs.")
        case .running:
            String(localized: "Your secretary started, but its session hasn't appeared here yet. Try again in a moment.")
        case .paused:
            String(localized: "Your secretary is paused. Your next message resumes it where it was.")
        case .ended:
            String(localized: "Your secretary's terminal ended (a restart, perhaps). Your next message brings it back.")
        case .stopped:
            String(localized: "Your secretary was stopped on purpose, so a message won't start it. Restore it to talk to it again.")
        case .elsewhere:
            String(localized: "The seat office::secretary has no session on this machine: it is someone else's, or it runs on another Mac.")
        }
    }
}
