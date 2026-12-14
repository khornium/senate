import AppKit
import SwiftUI
import SenateCore

/// A committee's governance: its agendas (with the Senate-wide ones in
/// force beside them, read-only) and its standing orders, each with how it
/// runs, its backlog, Run Now, Pause / Resume / Revoke and a new intake
/// token. Opened from the committee page's toolbar.
struct GovernanceSheet: View {
    let store: CoreStore
    @State private var model: GovernanceModel
    @State private var tab: Tab = .agendas
    @State private var editing: AgendaDraft?
    @Environment(\.dismiss) private var dismiss

    enum Tab: Hashable { case agendas, orders }

    init(store: CoreStore, committee: String) {
        self.store = store
        _model = State(initialValue: GovernanceModel(store: store, committee: committee))
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: Theme.Space.m) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: L("governance.title")).font(Theme.Fonts.heading)
                    Text(verbatim: model.committee).font(Theme.Fonts.meta).foregroundStyle(.secondary)
                }
                Spacer()
                Picker(L("governance.title"), selection: $tab) {
                    Text(verbatim: L("governance.agendas")).tag(Tab.agendas)
                    Text(verbatim: L("governance.orders")).tag(Tab.orders)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                .accessibilityIdentifier("governance-tab")
                Button {
                    Task { await model.load() }
                } label: {
                    Label(L("governance.reload"), systemImage: "arrow.clockwise")
                }
                .labelStyle(.iconOnly)
                .help(L("governance.reload"))
                .disabled(model.loading)
            }
            .padding(Theme.Space.l)
            Divider()
            if let error = model.error {
                Notice(text: error, symbol: "exclamationmark.triangle", tint: Theme.danger, fill: Theme.dangerContainer)
                    .padding([.horizontal, .top], Theme.Space.l)
                    .accessibilityIdentifier("governance-error")
            }
            Group {
                if let view = model.view {
                    switch tab {
                    case .agendas: agendas(view)
                    case .orders: orders(view)
                    }
                } else if model.loading {
                    ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    Color.clear
                }
            }
            Divider()
            HStack {
                if tab == .agendas {
                    Button {
                        editing = AgendaDraft(isNew: true)
                    } label: {
                        Label(L("agenda.new"), systemImage: "plus")
                    }
                    .disabled(!store.state.online)
                    .accessibilityIdentifier("agenda-new")
                }
                Spacer()
                Button(L("governance.done")) { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding(Theme.Space.m)
        }
        .frame(minWidth: 620, idealWidth: 680, minHeight: 520, idealHeight: 620)
        .task { await model.load() }
        .sheet(item: $editing) { draft in
            AgendaEditor(draft: draft) { saved in
                Task {
                    if await model.saveAgenda(name: saved.name, title: saved.title, active: saved.active,
                                              body: saved.body) {
                        editing = nil
                    }
                }
            } cancel: {
                editing = nil
            }
        }
    }

    // MARK: Agendas

    @ViewBuilder private func agendas(_ view: CommitteeGovernanceView) -> some View {
        List {
            if !view.officeAgendas.isEmpty {
                Section(L("governance.office_agendas")) {
                    ForEach(view.officeAgendas, id: \.name) { agenda in
                        AgendaRow(agenda: agenda, busy: false, edit: nil, toggle: nil)
                    }
                }
            }
            Section(L("governance.committee_agendas", view.committee)) {
                if view.agendas.isEmpty {
                    Text(verbatim: L("agenda.none")).foregroundStyle(.secondary)
                }
                ForEach(view.agendas, id: \.name) { agenda in
                    AgendaRow(
                        agenda: agenda,
                        busy: model.isBusy("agenda:\(agenda.name)"),
                        edit: { editing = AgendaDraft(agenda) },
                        toggle: {
                            Task {
                                await model.saveAgenda(name: agenda.name, title: agenda.title, active: !agenda.active,
                                                       body: agenda.body)
                            }
                        }
                    )
                }
            }
        }
        .listStyle(.inset)
    }

    // MARK: Standing orders

    @ViewBuilder private func orders(_ view: CommitteeGovernanceView) -> some View {
        List {
            if view.orders.isEmpty {
                Text(verbatim: L("order.none")).foregroundStyle(.secondary)
            }
            ForEach(view.orders, id: \.spec.name) { order in
                OrderRow(store: store, model: model, order: order)
            }
        }
        .listStyle(.inset)
    }
}

/// An agenda being written: new, or one set before.
struct AgendaDraft: Identifiable, Equatable {
    var id: String { isNew ? "new" : name }
    var isNew: Bool
    var name = ""
    var title = ""
    var active = true
    var body = ""

    init(isNew: Bool) { self.isNew = isNew }

    init(_ agenda: AgendaView) {
        isNew = false
        name = agenda.name
        title = agenda.title
        active = agenda.active
        body = agenda.body
    }

    /// A name is the agenda's key: lowercase letters, digits and dashes.
    var isValid: Bool {
        let key = name.trimmingCharacters(in: .whitespaces)
        return !key.isEmpty && !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && key.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" || $0 == "_" || $0 == "." }
    }
}

private struct AgendaRow: View {
    let agenda: AgendaView
    let busy: Bool
    let edit: (() -> Void)?
    let toggle: (() -> Void)?

    var body: some View {
        HStack(alignment: .top, spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: Theme.Space.s) {
                    Text(verbatim: agenda.title).font(Theme.Fonts.text.weight(.medium))
                    Pill(text: agenda.active ? L("agenda.active") : L("agenda.closed"),
                         tint: agenda.active ? Theme.success : Theme.onSurfaceVariant,
                         fill: agenda.active ? Theme.successContainer : Theme.containerHigh)
                    if agenda.readOnly {
                        Pill(text: L("agenda.senate_wide"), symbol: "lock", tint: Theme.onSurfaceVariant,
                             fill: Theme.containerHigh)
                    }
                }
                Text(verbatim: [agenda.name, L("agenda.set_by", agenda.updatedBy),
                                agenda.proposal.map { "#\($0)" }].compactMap { $0 }.joined(separator: " · "))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                if !agenda.body.isEmpty {
                    Text(verbatim: agenda.body)
                        .font(Theme.Fonts.row)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(3)
                }
            }
            Spacer(minLength: 0)
            if busy { ProgressView().controlSize(.small) }
            if let edit {
                Button(L("agenda.edit"), action: edit)
                    .buttonStyle(.borderless)
                    .disabled(busy)
            }
            if let toggle {
                Button(agenda.active ? L("agenda.close") : L("agenda.reopen"), action: toggle)
                    .buttonStyle(.borderless)
                    .disabled(busy)
                    .accessibilityIdentifier("agenda-toggle-\(agenda.name)")
            }
        }
        .padding(.vertical, 4)
    }
}

private struct AgendaEditor: View {
    @State var draft: AgendaDraft
    let save: (AgendaDraft) -> Void
    let cancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: draft.isNew ? L("agenda.new") : L("agenda.edit_heading", draft.name))
                .font(Theme.Fonts.heading)
            Form {
                TextField(L("agenda.name"), text: $draft.name)
                    .disabled(!draft.isNew)
                    .accessibilityIdentifier("agenda-name")
                TextField(L("agenda.title_field"), text: $draft.title)
                    .accessibilityIdentifier("agenda-title")
                Toggle(L("agenda.active"), isOn: $draft.active)
                TextField(L("agenda.body"), text: $draft.body, axis: .vertical)
                    .lineLimit(4...12)
                    .accessibilityIdentifier("agenda-body")
            }
            .formStyle(.grouped)
            HStack {
                Spacer()
                Button(L("desk.cancel"), role: .cancel, action: cancel)
                    .keyboardShortcut(.cancelAction)
                Button(L("agenda.save")) { save(draft) }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!draft.isValid)
                    .accessibilityIdentifier("agenda-save")
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 500)
    }
}

/// One standing order: state, last outcome, next tick, backlog; its
/// actions; its contract and backlog on disclosure.
private struct OrderRow: View {
    let store: CoreStore
    let model: GovernanceModel
    let order: StandingOrderView
    @State private var expanded = false
    @State private var confirmRevoke = false

    var body: some View {
        let name = order.spec.name
        let busy = model.isBusy("order:\(name)")
        let online = store.state.online
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(alignment: .firstTextBaseline, spacing: Theme.Space.s) {
                Text(verbatim: order.spec.title).font(Theme.Fonts.text.weight(.semibold))
                Pill(text: order.spec.state.title, tint: stateTint, fill: stateFill)
                if let outcome = order.lastOutcome {
                    Pill(text: outcome.title, tint: outcomeTint(outcome), fill: Theme.containerHigh)
                }
                Spacer()
                if busy { ProgressView().controlSize(.small) }
                if order.spec.state != .revoked {
                    Button(L("order.run_now")) { Task { await model.runNow(name) } }
                        .disabled(busy || !online || order.spec.state != .active)
                        .accessibilityIdentifier("order-run-\(name)")
                    Menu {
                        if order.spec.state == .active {
                            Button(L("order.pause")) { Task { await model.setState(name, .pause) } }
                        } else {
                            Button(L("order.resume")) { Task { await model.setState(name, .resume) } }
                        }
                        Divider()
                        Button(L("order.revoke"), role: .destructive) { confirmRevoke = true }
                    } label: {
                        Label(L("order.more"), systemImage: "ellipsis.circle")
                    }
                    .menuIndicator(.hidden)
                    .labelStyle(.iconOnly)
                    .fixedSize()
                    .disabled(busy || !online)
                    .accessibilityIdentifier("order-menu-\(name)")
                }
            }
            Text(verbatim: facts)
                .font(Theme.Fonts.meta)
                .foregroundStyle(.secondary)
            if let run = model.started[name] {
                Text(verbatim: L("order.started", Int64(run)))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.success)
            }
            if let token = model.issuedToken[name] {
                TokenBox(token: token) { model.forgetToken(name) }
            }
            DisclosureGroup(isExpanded: $expanded) {
                VStack(alignment: .leading, spacing: Theme.Space.m) {
                    OrderContractCard(spec: order.spec)
                    if order.spec.hasIntake {
                        backlog(name)
                        HStack {
                            Button {
                                Task { await model.issueToken(name, label: nil) }
                            } label: {
                                Label(L("order.new_token"), systemImage: "key")
                            }
                            .disabled(model.isBusy("token:\(name)") || !online || order.spec.state == .revoked)
                            .accessibilityIdentifier("order-token-\(name)")
                            Spacer()
                        }
                    }
                    if !order.rejections.isEmpty {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(verbatim: L("order.rejections")).font(Theme.Fonts.label)
                            ForEach(order.rejections, id: \.proposalSeq) { r in
                                Text(verbatim: "#\(r.proposalSeq) \(r.title) — \(r.rejectedBy)"
                                    + (r.reason.map { ": \($0)" } ?? ""))
                                    .font(Theme.Fonts.meta)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                .padding(.top, Theme.Space.s)
            } label: {
                Text(verbatim: L("order.details"))
                    .font(Theme.Fonts.meta)
            }
            .onChange(of: expanded) { _, open in
                if open, order.spec.hasIntake { Task { await model.loadMatters(name) } }
            }
        }
        .padding(.vertical, 6)
        .confirmationDialog(L("order.revoke_confirm", order.spec.title), isPresented: $confirmRevoke) {
            Button(L("order.revoke"), role: .destructive) { Task { await model.setState(name, .revoke) } }
        } message: {
            Text(verbatim: L("order.revoke_detail"))
        }
    }

    /// `rev 2 · approved by alice · next 04:00 · 3 pending`.
    private var facts: String {
        var parts = [L("order.rev", Int64(order.revision)), L("order.approved_by", order.approvedBy)]
        if let next = order.nextTick, order.spec.state == .active {
            parts.append(L("order.next", next.formatted(date: .abbreviated, time: .shortened)))
        }
        if let last = order.lastRunAt {
            parts.append(L("order.last_run", last.formatted(.relative(presentation: .named))))
        }
        if order.spec.hasIntake { parts.append(L("order.pending", Int64(order.pending))) }
        if let run = order.activeRun { parts.append(L("order.running", Int64(run.runSeq))) }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder private func backlog(_ name: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(verbatim: L("order.backlog")).font(Theme.Fonts.label)
            let matters = model.matters[name] ?? []
            if matters.isEmpty {
                Text(verbatim: order.pending == 0 ? L("order.backlog_empty") : order.pendingMatters.joined(separator: ", "))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
            }
            ForEach(matters, id: \.matter) { matter in
                HStack(alignment: .top, spacing: Theme.Space.s) {
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(verbatim: matter.matter).font(Theme.Fonts.code)
                            if matter.inRun {
                                Pill(text: L("order.in_run"), tint: Theme.primary, fill: Theme.primaryContainer)
                            }
                        }
                        Text(verbatim: matter.body)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                    }
                    Spacer()
                    Button(L("order.dismiss_matter")) {
                        Task { await model.dismiss(name, matter: matter.matter) }
                    }
                    .buttonStyle(.borderless)
                    .disabled(matter.inRun || model.isBusy("matter:\(name):\(matter.matter)") || !store.state.online)
                    .accessibilityIdentifier("matter-dismiss-\(matter.matter)")
                }
            }
        }
    }

    private var stateTint: Color {
        switch order.spec.state {
        case .active: Theme.success
        case .paused: Theme.attention
        case .revoked: Theme.danger
        }
    }

    private var stateFill: Color {
        switch order.spec.state {
        case .active: Theme.successContainer
        case .paused: Theme.attentionContainer
        case .revoked: Theme.dangerContainer
        }
    }

    private func outcomeTint(_ outcome: OrderOutcomeView) -> Color {
        switch outcome {
        case .clear: Theme.success
        case .finding: Theme.attention
        case .failed: Theme.danger
        }
    }
}

/// A new intake token, shown once: copy it now.
private struct TokenBox: View {
    let token: String
    let done: () -> Void
    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            Text(verbatim: L("order.token_once")).font(Theme.Fonts.meta).foregroundStyle(Theme.attention)
            HStack(spacing: Theme.Space.s) {
                Text(verbatim: token)
                    .font(Theme.Fonts.code)
                    .textSelection(.enabled)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer()
                Button {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(token, forType: .string)
                    copied = true
                } label: {
                    Label(copied ? L("order.copied") : L("order.copy"), systemImage: copied ? "checkmark" : "doc.on.doc")
                }
                .accessibilityIdentifier("token-copy")
                Button(L("governance.done"), action: done).buttonStyle(.borderless)
            }
        }
        .padding(Theme.Space.s)
        .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
    }
}
