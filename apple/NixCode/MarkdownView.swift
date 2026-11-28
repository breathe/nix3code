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
        }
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
