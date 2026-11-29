import Foundation

/// A search snippet from the core, with the hits in `[` `]`, split into
/// runs the list can render bold.
public struct Snippet: Sendable, Equatable {
    public struct Run: Sendable, Equatable {
        public var text: String
        public var hit: Bool

        public init(_ text: String, hit: Bool) {
            self.text = text
            self.hit = hit
        }
    }

    public var runs: [Run]

    public init(marked: String) {
        var runs: [Run] = []
        var buf = ""
        var inHit = false
        for c in marked {
            if c == "[" && !inHit {
                if !buf.isEmpty { runs.append(Run(buf, hit: false)) }
                buf = ""
                inHit = true
            } else if c == "]" && inHit {
                if !buf.isEmpty { runs.append(Run(buf, hit: true)) }
                buf = ""
                inHit = false
            } else {
                buf.append(c)
            }
        }
        // an unclosed bracket is shown as plain text
        if !buf.isEmpty { runs.append(Run(inHit ? "[" + buf : buf, hit: false)) }
        self.runs = runs
    }

    public var plain: String { runs.map(\.text).joined() }
}

/// Display formats: durations as digits, sizes in the user's locale.
public enum Format {
    /// `m:ss` below an hour, `h:mm:ss` above.
    public static func duration(ms: UInt64) -> String {
        let total = ms / 1000
        let h = total / 3600
        let m = (total % 3600) / 60
        let s = total % 60
        func two(_ v: UInt64) -> String { v < 10 ? "0\(v)" : "\(v)" }
        return h > 0 ? "\(h):\(two(m)):\(two(s))" : "\(m):\(two(s))"
    }

    /// Bytes as "0 B", "12 KB", "3.4 MB", "1.2 GB" (decimal units; the
    /// locale's decimal separator: "3,4 MB" in German).
    public static func bytes(_ b: UInt64, locale: Locale = .current) -> String {
        let units = ["B", "KB", "MB", "GB", "TB"]
        var v = Double(b)
        var i = 0
        while v >= 1000 && i < units.count - 1 {
            v /= 1000
            i += 1
        }
        if i == 0 { return "\(b) B" }
        let rounded = v >= 100 ? String(Int(v.rounded())) : String((v * 10).rounded() / 10)
        let text = rounded.hasSuffix(".0") ? String(rounded.dropLast(2)) : rounded
        return text.replacingOccurrences(of: ".", with: locale.decimalSeparator ?? ".") + " " + units[i]
    }
}

/// Lines for the reminders export and the "copy tasks" action: trimmed,
/// list bullets removed, empty lines and duplicates dropped.
public enum ActionItems {
    public static func clean(_ items: [String]) -> [String] {
        var seen = Set<String>()
        var out: [String] = []
        for raw in items {
            var t = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            for prefix in ["- [ ] ", "- [x] ", "- ", "* ", "• ", "– "] where t.hasPrefix(prefix) {
                t = String(t.dropFirst(prefix.count)).trimmingCharacters(in: .whitespaces)
                break
            }
            let key = t.lowercased()
            if t.isEmpty || seen.contains(key) { continue }
            seen.insert(key)
            out.append(t)
        }
        return out
    }

    /// Markdown for sharing: summary, tasks as checkboxes, open questions.
    public static func markdown(title: String?, summary: String?, tasks: [String], questions: [String]) -> String {
        var parts: [String] = []
        if let t = title, !t.isEmpty { parts.append("# \(t)") }
        if let s = summary, !s.isEmpty { parts.append(s) }
        let ts = clean(tasks)
        if !ts.isEmpty { parts.append("## " + tr("Tasks") + "\n" + ts.map { "- [ ] \($0)" }.joined(separator: "\n")) }
        let qs = clean(questions)
        if !qs.isEmpty { parts.append("## " + tr("Open questions") + "\n" + qs.map { "- \($0)" }.joined(separator: "\n")) }
        return parts.joined(separator: "\n\n")
    }
}
