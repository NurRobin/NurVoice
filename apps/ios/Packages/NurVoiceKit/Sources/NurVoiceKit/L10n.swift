import Foundation

/// A text in the user's language: `key` is the English text, a format
/// string when `args` follow (`%@` for strings, `%lld` for integers), and
/// the translations live in the app's string catalog
/// (apps/ios/Resources/Localizable.xcstrings), which every target that
/// links this package carries in its own bundle. Where there is no catalog
/// (Linux, `swift test`) the English text is the result.
///
/// For code that also builds on Linux; SwiftUI code takes
/// `String(localized:)` or a `Text` literal instead.
public func tr(_ key: String, _ args: any CVarArg...) -> String {
    let format = Bundle.main.localizedString(forKey: key, value: key, table: nil)
    return args.isEmpty ? format : String(format: format, locale: Locale.current, arguments: args)
}
