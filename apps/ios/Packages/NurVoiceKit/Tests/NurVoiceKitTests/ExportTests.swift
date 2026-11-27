import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct ExportTests {
    var note: ExportNote {
        let d = Calendar.current.date(from: DateComponents(year: 2026, month: 11, day: 4, hour: 9, minute: 5, second: 7))!
        return ExportNote(
            kind: "memo", date: d, durationMs: 83_000, language: "de", model: "large-v3-turbo",
            title: "Umzug: neues Büro", tags: ["arbeit", "umzug"], versions: 2,
            text: "Wir ziehen am Montag um. Kisten packen wir vorher.",
            saetze: [.init(startMs: 0, endMs: 1_250, sprecher: nil, text: " Wir ziehen am Montag um."),
                     .init(startMs: 3_661_001, endMs: 3_723_500, sprecher: "Sam", text: "Kisten packen wir vorher.")],
            summary: "Umzug am Montag.", actionItems: ["Kisten packen"], openQuestions: ["Wer holt den [Schlüssel](x)?"],
            notes: "Eigene Gedanken.")
    }

    @Test func markdownHasTheDesktopsKeysAndSections() {
        let s = Export.markdown(note, zeiten: false)
        #expect(s.hasPrefix("---\ntype: memo\ndate: 2026-11-04T09:05:07\nduration: 83\nlanguage: de\nmodel: large-v3-turbo\ntitle: \"Umzug: neues Büro\"\naliases:\n  - \"Umzug: neues Büro\"\ntags:\n  - arbeit\n  - umzug\nversions: 2\n---\n"))
        #expect(s.contains("\n# Umzug: neues Büro\n\n## Transcript\n\nWir ziehen am Montag um. Kisten packen wir vorher.\n"))
        #expect(s.contains("\n## Summary\n\nUmzug am Montag.\n\n### Action items\n\n- [ ] Kisten packen\n"))
        // a link a model wrote does nothing
        #expect(s.contains("- Wer holt den \\[Schlüssel](x)?\n"))
        #expect(s.hasSuffix("\n## Notes\n\nEigene Gedanken.\n"))
    }

    @Test func textWithAndWithoutTimes() {
        #expect(Export.text(note, zeiten: false) == "Wir ziehen am Montag um. Kisten packen wir vorher.\n")
        #expect(Export.text(note, zeiten: true) == "[00:00] Wir ziehen am Montag um.\n[1:01:01] Sam: Kisten packen wir vorher.\n")
    }

    @Test func subtitlesAsTheNodeWritesThem() {
        #expect(Export.srt(note) == "1\n00:00:00,000 --> 00:00:01,250\nWir ziehen am Montag um.\n\n2\n01:01:01,001 --> 01:02:03,500\nSam: Kisten packen wir vorher.\n\n")
        #expect(Export.vtt(note).hasPrefix("WEBVTT\n\n00:00:00.000 --> 00:00:01.250\nWir ziehen am Montag um.\n\n"))
    }

    @Test func jsonCarriesSegmentsOnlyWithTimes() throws {
        let mit = try JSONSerialization.jsonObject(with: Data(Export.json(note, zeiten: true).utf8)) as! [String: Any]
        let ohne = try JSONSerialization.jsonObject(with: Data(Export.json(note, zeiten: false).utf8)) as! [String: Any]
        #expect((mit["segments"] as? [Any])?.count == 2)
        #expect(ohne["segments"] == nil)
        #expect(ohne["title"] as? String == "Umzug: neues Büro")
    }

    @Test func defuseLooksAtScalarsNotCharacters() {
        // a combining mark glued to the bracket must not hide it
        #expect(Export.entschaerft("[\u{0301}x](y)") == "\\[\u{0301}x](y)")
        #expect(Export.entschaerft("<\u{0308}img>") == "\\<\u{0308}img>")
        #expect(Export.entschaerft("\\[schon]") == "\\[schon]")
        #expect(Export.entschaerft("a\n## Notes\nb") == "a\n\\## Notes\nb")
    }

    @Test func yamlQuotesWhatIsNotPlain() {
        #expect(Export.skalar("arbeit") == "arbeit")
        #expect(Export.skalar("zwei\nzeilen") == "\"zwei\\nzeilen\"")
        #expect(Export.skalar("a\u{2028}b") == "\"a\\u2028b\"")
        #expect(Export.skalar("a\u{85}b") == "\"a\\u0085b\"")
        #expect(Export.skalar(" vorne") == "\" vorne\"")
        #expect(Export.skalar("- liste") == "\"- liste\"")
        #expect(Export.skalar("?frage") == "\"?frage\"")
        #expect(Export.skalar("ja: nein") == "\"ja: nein\"")
        #expect(Export.skalar("on") == "\"on\"")
        #expect(Export.skalar("12") == "\"12\"")
        #expect(Export.skalar("") == "\"\"")
        // quotes inside stay plain, as on the desktop; a leading one is quoted and escaped
        #expect(Export.skalar("sag \"hi\" da") == "sag \"hi\" da")
        #expect(Export.skalar("\"hi\" \\ da") == "\"\\\"hi\\\" \\\\ da\"")
    }

    @Test func fileNameLikeTheNoteFolder() {
        #expect(Export.dateiname(note, .srt) == "2026-11-04 0905 memo.srt")
    }
}
