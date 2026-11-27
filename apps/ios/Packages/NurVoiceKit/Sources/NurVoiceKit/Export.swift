import Foundation

/// A recording as the files the export writes: the desktop's note file
/// (Markdown with frontmatter, the same keys and sections as the note
/// folder), plain text, subtitles (SRT, WebVTT, cues as the node writes
/// them) and JSON.
public struct ExportNote: Sendable, Equatable {
    public struct Satz: Sendable, Equatable {
        public var startMs: UInt64
        public var endMs: UInt64
        /// The speaker's label ("Sprecher 1", a name), nil for one voice.
        public var sprecher: String?
        public var text: String

        public init(startMs: UInt64, endMs: UInt64, sprecher: String?, text: String) {
            self.startMs = startMs
            self.endMs = endMs
            self.sprecher = sprecher
            self.text = text
        }
    }

    /// `memo`, `meeting` or `snippet`, as in the note folder.
    public var kind: String
    public var date: Date
    public var durationMs: UInt64
    public var language: String?
    public var model: String?
    public var title: String
    public var tags: [String]
    public var versions: Int
    /// The transcript as one text, for exports without times.
    public var text: String
    public var saetze: [Satz]
    public var summary: String?
    public var actionItems: [String]
    public var openQuestions: [String]
    public var notes: String

    public init(kind: String, date: Date, durationMs: UInt64, language: String?, model: String?, title: String,
                tags: [String], versions: Int, text: String, saetze: [Satz], summary: String?,
                actionItems: [String], openQuestions: [String], notes: String) {
        self.kind = kind
        self.date = date
        self.durationMs = durationMs
        self.language = language
        self.model = model
        self.title = title
        self.tags = tags
        self.versions = versions
        self.text = text
        self.saetze = saetze
        self.summary = summary
        self.actionItems = actionItems
        self.openQuestions = openQuestions
        self.notes = notes
    }
}

public enum ExportFormat: String, CaseIterable, Sendable, Identifiable {
    case text, markdown, srt, vtt, json

    public var id: String { rawValue }

    public var endung: String {
        switch self {
        case .text: "txt"
        case .markdown: "md"
        case .srt: "srt"
        case .vtt: "vtt"
        case .json: "json"
        }
    }

    /// Subtitles are times by nature; the others can do without.
    public var zeitenWaehlbar: Bool { self == .text || self == .markdown || self == .json }

    public func datei(_ n: ExportNote, zeiten: Bool) -> String {
        switch self {
        case .text: Export.text(n, zeiten: zeiten)
        case .markdown: Export.markdown(n, zeiten: zeiten)
        case .srt: Export.srt(n)
        case .vtt: Export.vtt(n)
        case .json: Export.json(n, zeiten: zeiten)
        }
    }
}

public enum Export {
    /// "[00:12] Sprecher 1: text" per sentence, or the running text.
    public static func text(_ n: ExportNote, zeiten: Bool) -> String {
        guard zeiten, !n.saetze.isEmpty else { return n.text.trimmingCharacters(in: .whitespacesAndNewlines) + "\n" }
        return n.saetze.map { s in
            "[\(kurz(s.startMs))] " + (s.sprecher.map { "\($0): " } ?? "") + s.text.trimmingCharacters(in: .whitespaces)
        }.joined(separator: "\n") + "\n"
    }

    /// The desktop's note file (`nurvoice_base::vault::render`): frontmatter,
    /// "# title", Transcript, Summary with Action items and Open questions,
    /// Notes. Model-written text is defused like there.
    public static func markdown(_ n: ExportNote, zeiten: Bool) -> String {
        var s = "---\n"
        s += "type: \(skalar(n.kind))\n"
        s += "date: \(iso(n.date))\n"
        s += "duration: \(n.durationMs / 1000)\n"
        if let l = n.language, !l.isEmpty { s += "language: \(skalar(l))\n" }
        if let m = n.model, !m.isEmpty { s += "model: \(skalar(m))\n" }
        s += "title: \(skalar(n.title))\n"
        s += n.title.isEmpty ? "aliases: []\n" : "aliases:\n  - \(skalar(n.title))\n"
        if n.tags.isEmpty {
            s += "tags: []\n"
        } else {
            s += "tags:\n" + n.tags.map { "  - \(skalar($0))\n" }.joined()
        }
        s += "versions: \(n.versions)\n"
        s += "---\n"
        if !n.title.isEmpty { s += "\n# \(entschaerft(eineZeile(n.title)))\n" }
        s += "\n## Transcript\n\n"
        let t = text(n, zeiten: zeiten).trimmingCharacters(in: .whitespacesAndNewlines)
        if !t.isEmpty { s += entschaerft(t) + "\n" }
        let fragen = n.openQuestions.filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
        let aufgaben = n.actionItems.filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
        if let sum = n.summary, !sum.isEmpty || !aufgaben.isEmpty || !fragen.isEmpty {
            s += "\n## Summary\n\n"
            let o = sum.trimmingCharacters(in: .whitespacesAndNewlines)
            if !o.isEmpty { s += entschaerft(o) + "\n" }
            if !aufgaben.isEmpty {
                s += "\n### Action items\n\n" + aufgaben.map { "- [ ] \(entschaerft(eineZeile($0)))\n" }.joined()
            }
            if !fragen.isEmpty {
                s += "\n### Open questions\n\n" + fragen.map { "- \(entschaerft(eineZeile($0)))\n" }.joined()
            }
        }
        s += "\n## Notes\n\n"
        let notes = n.notes.trimmingCharacters(in: .whitespacesAndNewlines)
        if !notes.isEmpty { s += notes + "\n" }
        return s
    }

    /// SubRip cues, numbered from 1, as the node writes them.
    public static func srt(_ n: ExportNote) -> String {
        cues(n).enumerated().map { i, c in
            "\(i + 1)\n\(stempel(c.startMs, ",")) --> \(stempel(c.endMs, ","))\n\(c.text)\n\n"
        }.joined()
    }

    public static func vtt(_ n: ExportNote) -> String {
        "WEBVTT\n\n" + cues(n).map { c in
            "\(stempel(c.startMs, ".")) --> \(stempel(c.endMs, "."))\n\(c.text)\n\n"
        }.joined()
    }

    public static func json(_ n: ExportNote, zeiten: Bool) -> String {
        struct Satz: Encodable {
            let start: Double
            let end: Double
            let speaker: String?
            let text: String
        }
        struct Datei: Encodable {
            let title: String
            let type: String
            let date: String
            let duration: Double
            let language: String?
            let model: String?
            let tags: [String]
            let text: String
            let segments: [Satz]?
            let summary: String?
            let actionItems: [String]
            let openQuestions: [String]
            let notes: String
        }
        let d = Datei(title: n.title, type: n.kind, date: iso(n.date), duration: Double(n.durationMs) / 1000,
                      language: n.language, model: n.model, tags: n.tags, text: n.text,
                      segments: zeiten ? n.saetze.map {
                          Satz(start: Double($0.startMs) / 1000, end: Double($0.endMs) / 1000, speaker: $0.sprecher,
                               text: $0.text.trimmingCharacters(in: .whitespaces))
                      } : nil,
                      summary: n.summary, actionItems: n.actionItems, openQuestions: n.openQuestions, notes: n.notes)
        let e = JSONEncoder()
        e.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        return (try? e.encode(d)).flatMap { String(data: $0, encoding: .utf8) }.map { $0 + "\n" } ?? "{}\n"
    }

    /// A file name: "2026-11-24 0947 memo.md", as the note folder names notes.
    public static func dateiname(_ n: ExportNote, _ f: ExportFormat) -> String {
        let c = Calendar.current.dateComponents([.year, .month, .day, .hour, .minute], from: n.date)
        return String(format: "%04d-%02d-%02d %02d%02d %@.%@", c.year ?? 0, c.month ?? 0, c.day ?? 0, c.hour ?? 0,
                      c.minute ?? 0, n.kind, f.endung)
    }

    // MARK: helpers

    private static func cues(_ n: ExportNote) -> [ExportNote.Satz] {
        let s = n.saetze.filter { !$0.text.trimmingCharacters(in: .whitespaces).isEmpty }
        if !s.isEmpty {
            return s.map { var c = $0; c.text = ($0.sprecher.map { "\($0): " } ?? "") + $0.text.trimmingCharacters(in: .whitespaces); return c }
        }
        let t = n.text.trimmingCharacters(in: .whitespacesAndNewlines)
        return t.isEmpty ? [] : [ExportNote.Satz(startMs: 0, endMs: n.durationMs, sprecher: nil, text: t)]
    }

    static func stempel(_ ms: UInt64, _ trenner: String) -> String {
        let h = ms / 3_600_000, m = ms % 3_600_000 / 60_000, s = ms % 60_000 / 1000, r = ms % 1000
        return String(format: "%02llu:%02llu:%02llu%@%03llu", h, m, s, trenner, r)
    }

    static func kurz(_ ms: UInt64) -> String {
        let s = ms / 1000
        return s >= 3600 ? String(format: "%llu:%02llu:%02llu", s / 3600, s % 3600 / 60, s % 60)
            : String(format: "%02llu:%02llu", s / 60, s % 60)
    }

    static func iso(_ d: Date) -> String {
        let c = Calendar.current.dateComponents([.year, .month, .day, .hour, .minute, .second], from: d)
        return String(format: "%04d-%02d-%02dT%02d:%02d:%02d", c.year ?? 0, c.month ?? 0, c.day ?? 0, c.hour ?? 0,
                      c.minute ?? 0, c.second ?? 0)
    }

    static func eineZeile(_ s: String) -> String {
        s.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    /// A YAML scalar as the desktop writes it (`scalar` in
    /// crates/nurvoice-base/src/vault.rs; keep both in step): plain when
    /// that is safe, else in double quotes with backslash, quote and every
    /// control scalar escaped. Line and paragraph separators count as
    /// control here, so no value can break the front matter's lines.
    static func skalar(_ s: String) -> String {
        let anfang: Set<Character> = ["-", "?", ":", ",", "[", "]", "{", "}", "#", "&", "*", "!", "|", ">", "'",
                                      "\"", "%", "@", "`"]
        let woerter: Set<String> = ["true", "false", "yes", "no", "on", "off", "null", "~", "y", "n"]
        let schlicht = !s.isEmpty
            && s.trimmingCharacters(in: .whitespacesAndNewlines) == s
            && !anfang.contains(s.first!)
            && !s.contains(": ") && !s.contains(" #") && !s.hasSuffix(":")
            && !s.unicodeScalars.contains(where: steuer)
            && Double(s) == nil
            && !woerter.contains(s.lowercased())
        if schlicht { return s }
        var out = "\""
        for u in s.unicodeScalars {
            switch u {
            case "\"": out += "\\\""
            case "\\": out += "\\\\"
            case "\n": out += "\\n"
            case "\t": out += "\\t"
            case _ where steuer(u): out += String(format: "\\u%04x", u.value)
            default: out.unicodeScalars.append(u)
            }
        }
        return out + "\""
    }

    /// Control scalars (C0, DEL, C1 with U+0085) and the line and paragraph
    /// separators U+2028, U+2029.
    static func steuer(_ u: Unicode.Scalar) -> Bool {
        CharacterSet.controlCharacters.contains(u) || u.value == 0x85 || u.value == 0x2028 || u.value == 0x2029
    }

    /// Text a model wrote, made harmless for Markdown, like the desktop's
    /// `defuse` (crates/nurvoice-base/src/vault.rs): `[`, `<`, backticks and
    /// `~` (links, images, embeds, HTML, code a plugin runs) get a
    /// backslash; one already escaped stays. Scalar by scalar, so a
    /// combining mark on the character does not hide it. Stricter than the
    /// desktop: inline code is escaped too. A line starting with "## " is
    /// written "\## " so it cannot open a section of its own (`guard`).
    static func entschaerft(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        var escaped = false
        for u in text.unicodeScalars {
            if !escaped, u == "[" || u == "<" || u == "`" || u == "~" { out.append("\\") }
            out.append(u)
            escaped = u == "\\" && !escaped
        }
        return String(out).split(separator: "\n", omittingEmptySubsequences: false).map { l in
            l.hasPrefix("## ") || l.hasPrefix("\\## ") ? "\\" + l : String(l)
        }.joined(separator: "\n")
    }
}
