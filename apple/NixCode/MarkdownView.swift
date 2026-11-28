import SwiftUI

/// Draws the blocks the Rust core parsed: a flat list, so a plain loop lays it out.
struct MarkdownView: View {
    let blocks: [MdBlock]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in
                BlockView(block: block)
                    .padding(.leading, CGFloat(block.depth) * 18 + (block.quoted ? 12 : 0))
                    .foregroundStyle(block.quoted ? .secondary : .primary)
                    .overlay(alignment: .leading) {
                        if block.quoted { Rectangle().fill(.tertiary).frame(width: 3) }
                    }
            }
        }
    }
}

private struct BlockView: View {
    let block: MdBlock

    var body: some View {
        switch block.kind {
        case .paragraph:
            Text(attributed(block.spans))
        case .heading(let level):
            Text(attributed(block.spans)).font(level == 1 ? .title2 : level == 2 ? .title3 : .headline)
        case .code(let language):
            VStack(alignment: .leading, spacing: 2) {
                if let language { Text(language).font(.caption2).foregroundStyle(.secondary) }
                Code(text: block.code)
            }
        case .listItem(let marker):
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(marker).foregroundStyle(.secondary).monospacedDigit()
                Text(attributed(block.spans))
            }
        case .rule:
            Divider()
        case .table(let columns):
            TableView(cells: block.cells, columns: max(Int(columns), 1))
        }
    }
}

/// A table sized to its content: the header row in bold, hairlines between rows.
private struct TableView: View {
    let cells: [[MdSpan]]
    let columns: Int

    var body: some View {
        let rows = stride(from: 0, to: cells.count, by: columns).map { Array(cells[$0..<min($0 + columns, cells.count)]) }
        Grid(alignment: .leading, horizontalSpacing: 20, verticalSpacing: 0) {
            ForEach(Array(rows.enumerated()), id: \.offset) { index, row in
                if index > 0 { Divider() }
                GridRow {
                    ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                        Text(attributed(cell))
                            .fontWeight(index == 0 ? .semibold : .regular)
                            .padding(.vertical, 5)
                    }
                }
            }
        }
        .padding(.horizontal, 10)
        .overlay(RoundedRectangle(cornerRadius: 6).stroke(.quaternary))
    }
}

private func attributed(_ spans: [MdSpan]) -> AttributedString {
    var out = AttributedString()
    for span in spans {
        var part = AttributedString(span.text)
        var intent: InlinePresentationIntent = []
        if span.bold { intent.insert(.stronglyEmphasized) }
        if span.italic { intent.insert(.emphasized) }
        if span.code { intent.insert(.code) }
        if span.strike { intent.insert(.strikethrough) }
        part.inlinePresentationIntent = intent
        if let link = span.link, let url = URL(string: link) { part.link = url }
        out += part
    }
    return out
}
