import SwiftUI

struct ContentView: View {
    @State private var model = CoreModel()

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(model.greeting).font(.title2)
            Text("push ticks: \(model.pushTicks.map(String.init).joined(separator: " "))")
            Text("pull ticks: \(model.pullTicks.map(String.init).joined(separator: " "))")
        }
        .padding()
        .frame(minWidth: 320, minHeight: 160, alignment: .topLeading)
        .task { await model.start() }
    }
}

#Preview {
    ContentView()
}
