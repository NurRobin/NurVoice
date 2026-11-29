import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "export.": one recording as a file in the desktop's formats (text,
/// the note file as Markdown, SRT, WebVTT, JSON), with or without times
/// where the format allows the choice, then the system's share sheet,
/// which also saves to Files.
struct ExportBlatt: View {
    @Environment(\.dismiss) private var dismiss
    let note: ExportNote
    @AppStorage("exportFormat") private var format = ExportFormat.markdown
    @AppStorage("exportZeiten") private var zeiten = true
    @State private var datei: URL?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    Abschnitt("format")
                    Optionen("Format", auswahl: $format, optionen: ExportFormat.allCases.map { ($0, Self.name($0)) })
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .overlay(alignment: .bottom) { Linie() }
                    EZeile(String(localized: "with timestamps")) {
                        Toggle(isOn: format.zeitenWaehlbar ? $zeiten : .constant(true)) { EmptyView() }
                            .toggleStyle(.schalter)
                            .fixedSize()
                            .disabled(!format.zeitenWaehlbar)
                            .accessibilityLabel("With timestamps")
                    }
                    Group {
                        if let datei {
                            ShareLink(item: datei) {
                                TastenInhalt(String(localized: "share or save"), symbol: "square.and.arrow.up", breit: true)
                            }
                            .buttonStyle(TasteStyle(.primary))
                        } else {
                            Taste(String(localized: "share or save"), art: .primary, symbol: "square.and.arrow.up", breit: true) {}
                                .disabled(true)
                        }
                    }
                    .padding(.top, 18)
                    Beschriftung(Export.dateiname(note, format))
                        .padding(.top, 10)
                        .accessibilityLabel("File \(Export.dateiname(note, format))")
                }
                .padding(.horizontal, T.Raum.rand)
                .padding(.top, 8)
                .padding(.bottom, 24)
            }
            .scrollBounceBehavior(.basedOnSize)
            .background(T.paper)
            .navigationTitle("export.")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(role: .close) { dismiss() }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .task(id: "\(format.rawValue)·\(zeiten)") { schreibe() }
    }

    static func name(_ f: ExportFormat) -> String {
        switch f {
        case .text: "txt"
        case .markdown: "md"
        case .srt: "srt"
        case .vtt: "vtt"
        case .json: "json"
        }
    }

    /// Writes the file the share sheet hands on into a folder of its own.
    private func schreibe() {
        let ordner = FileManager.default.temporaryDirectory.appendingPathComponent("export", isDirectory: true)
        try? FileManager.default.removeItem(at: ordner)
        try? FileManager.default.createDirectory(at: ordner, withIntermediateDirectories: true)
        let url = ordner.appendingPathComponent(Export.dateiname(note, format))
        do {
            try format.datei(note, zeiten: zeiten).write(to: url, atomically: true, encoding: .utf8)
            datei = url
        } catch {
            datei = nil
        }
    }
}

extension RecordingDetail {
    /// The recording as the export takes it.
    var exportNote: ExportNote {
        let art: String = switch summary.kind?.key ?? .memo {
        case .memo: "snippet"
        case .note: "memo"
        case .meeting: "meeting"
        }
        return ExportNote(
            kind: art, date: summary.startedAt, durationMs: summary.durationMs, language: language,
            model: transcript?.model, title: summary.title ?? "", tags: summary.tags, versions: transcripts.count,
            text: transcript?.text ?? "",
            saetze: (transcript?.segments ?? []).map {
                .init(startMs: $0.startMs, endMs: $0.endMs,
                      sprecher: SpeakerLabel.label(for: $0.speaker, names: speakerNames), text: $0.text)
            },
            summary: latestSummary?.text, actionItems: ActionItems.clean(latestSummary?.actionItems ?? []),
            openQuestions: ActionItems.clean(latestSummary?.openQuestions ?? []), notes: notes ?? "")
    }
}
