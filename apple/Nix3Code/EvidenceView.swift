import SwiftUI

/// Single-host Provable Evidence sheet (`provable.status.v4`, on-demand `provable.change.v2`
/// and `provable.evidence.v1`). Pure rendering of views from the Rust core.
struct EvidenceView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    @State private var selectedHostId: String = ""
    @State private var overview: EvidenceOverviewView?
    @State private var change: ChangeDetailView?
    @State private var detail: EvidenceDetailView?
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
                        changeSection(change)
                    }
                    if let detail {
                        judgementSection(detail)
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
    private func overviewSection(_ ov: EvidenceOverviewView) -> some View {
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
                    Text("[\(reason.kind)] \(reason.text)")
                        .font(.caption)
                }
            }
        }

        if !ov.deploying.isEmpty {
            GroupBox("Deployments") {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(ov.deploying, id: \.name) { dep in
                        HStack(spacing: 6) {
                            Text(dep.inPlace ? "in place" : "pending")
                                .font(.caption2.bold())
                                .padding(.horizontal, 6).padding(.vertical, 2)
                                .background((dep.inPlace ? Color.green : Color.orange).opacity(0.16), in: Capsule())
                                .foregroundStyle(dep.inPlace ? .green : .orange)
                            Text(dep.name).font(.callout.bold())
                            Text("\(dep.target) @ \(dep.shortCommit)")
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                            if let why = dep.waitingWhy {
                                Text("waiting: \(why)")
                                    .font(.caption)
                                    .foregroundStyle(.orange)
                            }
                        }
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
                            Text("\(repo.checksOk) ok / \(repo.checksAttention) attn / \(repo.checksFailing) fail")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            if repo.runningCount > 0 {
                                Text("\(repo.runningCount) running")
                                    .font(.caption)
                                    .foregroundStyle(.blue)
                            }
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
                        ForEach(repo.targets, id: \.target) { t in
                            Text("target \(t.target): \(t.shortCommit) (\(t.at))")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        ForEach(Array(repo.takes.enumerated()), id: \.offset) { _, take in
                            Text("take \(take.input) @ \(take.shortCommit) — \(take.said)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    Divider()
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder
    private func changeSection(_ ch: ChangeDetailView) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text("Change Progress").font(.headline)
                    stateBadge(ch.stands, label: ch.standsLabel)
                    Text("\(ch.target) @ \(ch.shortCommit)")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(ch.schema).font(.caption2).foregroundStyle(.secondary)
                }
                if !ch.subject.isEmpty {
                    Text(ch.subject).font(.callout)
                }
                ForEach(Array(ch.stages.enumerated()), id: \.offset) { _, stage in
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 6) {
                            stateBadge(stage.state, label: stage.stateLabel)
                            Text(stage.stage).font(.callout.bold())
                            Text(stage.said).font(.caption).foregroundStyle(.secondary)
                        }
                        ForEach(Array(stage.parts.enumerated()), id: \.offset) { _, part in
                            HStack(spacing: 6) {
                                stateBadge(part.state, label: part.stateLabel)
                                Text(part.who).font(.caption.bold())
                                Text(part.said).font(.caption)
                                if let at = part.at {
                                    Text("(\(at))").font(.caption2).foregroundStyle(.secondary)
                                }
                            }
                            .padding(.leading, 14)
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder
    private func judgementSection(_ ev: EvidenceDetailView) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text("Judgement & Evidence Chain").font(.headline)
                    pill(ev.complete ? "complete" : "incomplete", color: ev.complete ? .green : .orange)
                    pill(ev.admitted ? "admitted" : "not admitted", color: ev.admitted ? .green : .red)
                    Text("\(ev.target) @ \(ev.shortCommit)")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(ev.schema).font(.caption2).foregroundStyle(.secondary)
                }
                if let ch = ev.channel {
                    let keys = ch.signedBy.isEmpty ? "none" : ch.signedBy.joined(separator: " · ")
                    Text("Channel: signed=\(ch.signed ? "yes" : "no") · names=\(ch.names ?? "—") · at=\(ch.at ?? "—") · signed_by: \(keys)")
                        .font(.caption)
                }
                if !ev.gaps.isEmpty {
                    Text("Gaps: \(ev.gaps.joined(separator: "; "))")
                        .font(.caption)
                        .foregroundStyle(.red)
                }
                ForEach(Array(ev.requirements.enumerated()), id: \.offset) { _, req in
                    HStack(spacing: 6) {
                        pill(req.met ? "met" : "unmet", color: req.met ? .green : .red)
                        Text(req.name).font(.caption.bold())
                        Text(req.said).font(.caption)
                        if let conf = req.confined {
                            let confColor: Color = switch conf {
                            case "provable": .green
                            case "inherited": .blue
                            case "none": .orange
                            default: .secondary
                            }
                            pill("confined: \(conf)", color: confColor)
                        }
                        if let by = req.signedBy {
                            Text("by \(by)")
                                .font(.caption2.monospaced())
                                .foregroundStyle(.secondary)
                        }
                    }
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
