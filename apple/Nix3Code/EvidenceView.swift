import SwiftUI

/// Single-host Provable Evidence sheet (`provable.status.v4`, on-demand `provable.change.v2`
/// and `provable.evidence.v1`). Pure native rendering of compact Evidence panels from Rust.
struct EvidenceView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    @State private var selectedHostId: String = ""
    @State private var overview: EvidenceOverviewPanel?
    @State private var change: EvidenceSectionPanel?
    @State private var detail: EvidenceSectionPanel?
    @State private var loading = false
    @State private var errorMessage: String?
    @State private var overviewSeq: UInt64 = 0
    @State private var changeSeq: UInt64 = 0
    @State private var detailSeq: UInt64 = 0

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    hostPicker
                    if let errorMessage {
                        Text("Evidence error: \(errorMessage)")
                            .font(.callout)
                            .foregroundStyle(.red)
                            .padding(10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Color.red.opacity(0.10), in: RoundedRectangle(cornerRadius: 8))
                    }
                    if let overview {
                        overviewSection(overview)
                    } else if loading {
                        ProgressView("Loading status.json…")
                    } else {
                        ContentUnavailableView(
                            "No evidence loaded",
                            systemImage: "checkmark.shield",
                            description: Text("Select a host and tap Refresh to read its cached Provable status.")
                        )
                    }
                    if let change {
                        sectionPanel(change)
                    }
                    if let detail {
                        sectionPanel(detail)
                    }
                }
                .padding()
            }
            .navigationTitle("Provable Evidence")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await loadOverview() }
                    } label: {
                        Label("Refresh", systemImage: "arrow.clockwise")
                    }
                    .disabled(loading || selectedHostId.isEmpty)
                }
            }
            .task {
                if selectedHostId.isEmpty {
                    selectedHostId = model.thread?.info.hostId ?? model.hosts.first?.id ?? ""
                }
                if !selectedHostId.isEmpty {
                    await loadOverview()
                }
            }
        }
        .panelSize(width: 720, height: 620)
    }

    @ViewBuilder
    private var hostPicker: some View {
        if model.hosts.count > 1 {
            Picker("Host", selection: $selectedHostId) {
                ForEach(model.hosts, id: \.id) { host in
                    Text(host.name).tag(host.id)
                }
            }
            .pickerStyle(.segmented)
            .onChange(of: selectedHostId) { _, _ in
                overviewSeq &+= 1
                changeSeq &+= 1
                detailSeq &+= 1
                overview = nil
                change = nil
                detail = nil
                errorMessage = nil
                Task { await loadOverview() }
            }
        }
    }

    @ViewBuilder
    private func overviewSection(_ ov: EvidenceOverviewPanel) -> some View {
        let held = !ov.held.isEmpty
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    levelBadge(ov.level)
                    Text(ov.hostName).font(.headline)
                    Spacer()
                    Text("\(ov.schema) · \(ov.at)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if held {
                    Label(
                        "Machine held (\(ov.held.joined(separator: ", "))) — on-demand Change & Judgement queries paused.",
                        systemImage: "lock.fill"
                    )
                    .font(.callout)
                    .foregroundStyle(.purple)
                    .padding(8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.purple.opacity(0.12), in: RoundedRectangle(cornerRadius: 6))
                }
                if !ov.waiting.isEmpty {
                    Text("Waiting: \(ov.waiting.joined(separator: ", "))")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                ForEach(Array(ov.reasons.enumerated()), id: \.offset) { _, reason in
                    Text(reason).font(.caption)
                }
            }
        }

        if !ov.deployments.isEmpty {
            GroupBox("Deployments") {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(Array(ov.deployments.enumerated()), id: \.offset) { _, dep in
                        EvidenceEntryRow(entry: dep, indented: false)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }

        GroupBox("Repositories (\(ov.repositories.count))") {
            VStack(alignment: .leading, spacing: 10) {
                ForEach(ov.repositories, id: \.folder) { repo in
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 8) {
                            levelBadge(repo.level)
                            Text(repo.name).font(.callout.bold())
                            Text(repo.summary)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Spacer()
                            Button("Change") {
                                Task { await loadChange(hostId: ov.hostId, folder: repo.folder, target: repo.defaultTarget) }
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(held || loading)
                            Button("Judgement") {
                                Task { await loadDetail(hostId: ov.hostId, folder: repo.folder, target: repo.defaultTarget) }
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(held || loading)
                        }
                        Text("\(repo.folder) · updated \(repo.updatedAt)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                        ForEach(Array(repo.details.enumerated()), id: \.offset) { _, item in
                            EvidenceEntryRow(entry: item, indented: false)
                        }
                    }
                    Divider()
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder
    private func sectionPanel(_ panel: EvidenceSectionPanel) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text(panel.title).font(.headline)
                    if let st = panel.state, let label = panel.stateLabel {
                        stateBadge(st, label: label)
                    }
                    ForEach(Array(panel.badges.enumerated()), id: \.offset) { _, badge in
                        pill(badge.label, color: toneColor(badge.tone))
                    }
                    Text(panel.subtitle)
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(panel.schema).font(.caption2).foregroundStyle(.secondary)
                }
                if let summary = panel.summary {
                    Text(summary).font(.callout)
                }
                ForEach(Array(panel.facts.enumerated()), id: \.offset) { _, fact in
                    Text("\(fact.label): \(fact.value)").font(.caption)
                }
                if !panel.alerts.isEmpty {
                    Text("Gaps: \(panel.alerts.joined(separator: "; "))")
                        .font(.caption)
                        .foregroundStyle(.red)
                }
                ForEach(Array(panel.entries.enumerated()), id: \.offset) { _, entry in
                    EvidenceEntryRow(entry: entry, indented: false)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func levelBadge(_ level: EvidenceLevel) -> some View {
        let (label, color): (String, Color) = switch level {
        case .ok: ("ok", .green)
        case .attention: ("attention", .orange)
        case .failing: ("failing", .red)
        case .unknown: ("unknown", .gray)
        }
        return pill(label, color: color)
    }

    private func toneColor(_ tone: EvidenceTone) -> Color {
        switch tone {
        case .good: .green
        case .info: .blue
        case .warning: .orange
        case .danger: .red
        case .held: .purple
        case .neutral: .secondary
        }
    }

    /// Five visually distinct states: never collapse `notSeen` and `unread` into one grey.
    private func stateBadge(_ state: EvidenceState, label: String) -> some View {
        let color: Color = switch state {
        case .done: .green
        case .waiting: .orange
        case .held: .purple
        case .notSeen: .blue
        case .unread: .red
        case .unknown: .gray
        }
        return pill(label, color: color)
    }

    private func pill(_ text: String, color: Color) -> some View {
        Text(text)
            .font(.caption2.bold())
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.16), in: Capsule())
            .foregroundStyle(color)
    }

    private func loadOverview() async {
        guard !selectedHostId.isEmpty else { return }
        overviewSeq &+= 1
        let seq = overviewSeq
        let hostId = selectedHostId
        loading = true
        errorMessage = nil
        let result = await model.evidenceOverview(host: hostId)
        guard seq == overviewSeq, hostId == selectedHostId else { return }
        switch result {
        case .success(let ov): overview = ov
        case .failure(let err): errorMessage = err.message
        }
        loading = false
    }

    private func loadChange(hostId: String, folder: String, target: String?) async {
        changeSeq &+= 1
        let seq = changeSeq
        loading = true
        errorMessage = nil
        let result = await model.evidenceChange(host: hostId, folder: folder, target: target)
        guard seq == changeSeq, hostId == selectedHostId else { return }
        switch result {
        case .success(let ch): change = ch
        case .failure(let err): errorMessage = err.message
        }
        loading = false
    }

    private func loadDetail(hostId: String, folder: String, target: String) async {
        detailSeq &+= 1
        let seq = detailSeq
        loading = true
        errorMessage = nil
        let result = await model.evidenceDetail(host: hostId, folder: folder, target: target)
        guard seq == detailSeq, hostId == selectedHostId else { return }
        switch result {
        case .success(let ev): detail = ev
        case .failure(let err): errorMessage = err.message
        }
        loading = false
    }
}

private struct EvidenceEntryRow: View {
    let entry: EvidenceEntry
    let indented: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                if let st = entry.state, let label = entry.stateLabel {
                    pill(label, color: stateColor(st))
                }
                ForEach(Array(entry.badges.enumerated()), id: \.offset) { _, badge in
                    pill(badge.label, color: toneColor(badge.tone))
                }
                Text(entry.title).font(.caption.bold())
                if let subtitle = entry.subtitle {
                    Text(subtitle).font(.caption.monospaced()).foregroundStyle(.secondary)
                }
                if let said = entry.said {
                    Text(said).font(.caption)
                }
                if let at = entry.at {
                    Text("(\(at))").font(.caption2).foregroundStyle(.secondary)
                }
                ForEach(Array(entry.facts.enumerated()), id: \.offset) { _, fact in
                    Text("\(fact.label) \(fact.value)")
                        .font(.caption2.monospaced())
                        .foregroundStyle(.secondary)
                }
            }
            .padding(.leading, indented ? 14 : 0)
            .accessibilityElement(children: .combine)

            ForEach(Array(entry.children.enumerated()), id: \.offset) { _, child in
                EvidenceEntryRow(entry: child, indented: true)
            }
        }
    }

    private func toneColor(_ tone: EvidenceTone) -> Color {
        switch tone {
        case .good: .green
        case .info: .blue
        case .warning: .orange
        case .danger: .red
        case .held: .purple
        case .neutral: .secondary
        }
    }

    private func stateColor(_ state: EvidenceState) -> Color {
        switch state {
        case .done: .green
        case .waiting: .orange
        case .held: .purple
        case .notSeen: .blue
        case .unread: .red
        case .unknown: .gray
        }
    }

    private func pill(_ text: String, color: Color) -> some View {
        Text(text)
            .font(.caption2.bold())
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.16), in: Capsule())
            .foregroundStyle(color)
    }
}
