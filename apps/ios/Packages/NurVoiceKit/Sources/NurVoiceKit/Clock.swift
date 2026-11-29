import Foundation

/// 12 or 24 hours: the system's choice (region and the "24-Hour Time"
/// switch), or one the user set in the app.
public enum ClockStyle: String, Codable, CaseIterable, Sendable {
    case automatic
    case h24
    case h12
}

/// Every clock time the app shows goes through here, so the setting
/// `AppSettings.clock` holds everywhere.
public enum Clock {
    /// Set by the app from its settings.
    nonisolated(unsafe) public static var style: ClockStyle = .automatic

    /// "14:30" / "2:30 PM".
    public static func time(_ d: Date, style: ClockStyle = Clock.style, locale: Locale = .current,
                            calendar: Calendar = .current) -> String {
        format(d, date: "", style: style, locale: locale, calendar: calendar)
    }

    /// A date and the time in one, the date part as a template
    /// (`"dM"`: "26.11., 14:30" / "11/26, 2:30 PM").
    public static func format(_ d: Date, date template: String, style: ClockStyle = Clock.style,
                              locale: Locale = .current, calendar: Calendar = .current) -> String {
        let f = DateFormatter()
        f.calendar = calendar
        f.timeZone = calendar.timeZone
        f.locale = locale
        f.setLocalizedDateFormatFromTemplate(template + hours(style) + "mm")
        return f.string(from: d)
    }

    /// A date without time, as a template (`"dM"`: "28.11." / "11/28").
    public static func date(_ d: Date, _ template: String, locale: Locale = .current,
                            calendar: Calendar = .current) -> String {
        let f = DateFormatter()
        f.calendar = calendar
        f.timeZone = calendar.timeZone
        f.locale = locale
        f.setLocalizedDateFormatFromTemplate(template)
        return f.string(from: d)
    }

    /// The time of a small dot readout: with 12 hours the shortest day-half
    /// mark the language has ("2:30 p").
    public static func compact(_ d: Date, style: ClockStyle = Clock.style, locale: Locale = .current,
                               calendar: Calendar = .current) -> String {
        guard uses12Hours(style, locale: locale) else { return time(d, style: style, locale: locale, calendar: calendar) }
        let f = DateFormatter()
        f.calendar = calendar
        f.timeZone = calendar.timeZone
        f.locale = locale
        f.setLocalizedDateFormatFromTemplate("hmmaaaaa")
        return f.string(from: d)
    }

    /// Whether times come out with 12 hours.
    public static func uses12Hours(_ style: ClockStyle = Clock.style, locale: Locale = .current) -> Bool {
        switch style {
        case .h24: false
        case .h12: true
        case .automatic: DateFormatter.dateFormat(fromTemplate: "j", options: 0, locale: locale)?.contains("a") ?? false
        }
    }

    private static func hours(_ style: ClockStyle) -> String {
        switch style {
        case .automatic: "jj"
        case .h24: "HH"
        case .h12: "ha"
        }
    }
}
