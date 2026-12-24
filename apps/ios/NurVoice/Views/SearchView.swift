import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// The search tab: searches the collection (titles, notes, transcripts,
/// tags) and opens a hit in its own stack.
struct SearchView: View {
    @Environment(AppModel.self) private var model
    @Binding var query: String

    var body: some View {
        @Bindable var model = model
        let hits = model.search(query)
        NavigationStack(path: $model.suchPfad) {
            List {
                ForEach(hits, id: \.recording.id) { hit in
                    Button {
                        model.suchPfad.append(hit.recording.id)
                    } label: {
                        VStack(alignment: .leading, spacing: 0) {
                            AufnahmeZeile(summary: hit.recording, item: model.wegItem(for: hit.recording.id))
                            SnippetText(snippet: Snippet(marked: hit.snippet))
                                .nvStil(.fein)
                                .foregroundStyle(T.muted)
                                .padding(.bottom, 12)
                        }
                    }
                    .buttonStyle(.zeile)
                    .listRowInsets(EdgeInsets(top: 0, leading: T.Raum.rand, bottom: 0, trailing: T.Raum.rand))
                    .listRowSeparator(.hidden)
                    .listRowBackground(T.canvas)
                    .overlay(alignment: .bottom) { Linie() }
                    .accessibilityElement(children: .combine)
                }
            }
            .listStyle(.plain)
            .lesespalte()
            .scrollContentBackground(.hidden)
            .background(T.canvas)
            .overlay {
                if query.trimmingCharacters(in: .whitespaces).isEmpty {
                    ContentUnavailableView {
                        Text("search.").nvStil(.titelBlatt).foregroundStyle(T.ink)
                    }
                } else if hits.isEmpty {
                    ContentUnavailableView.search(text: query)
                }
            }
            .navigationTitle("search.")
            .navigationDestination(for: String.self) { id in
                RecordingDetailScreen(recordingID: id)
                    .environment(\.krumen, model.krumenSuche)
            }
        }
    }
}
