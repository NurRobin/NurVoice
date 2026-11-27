import UIKit

/// Copies transcript text. It goes to the general pasteboard as before,
/// Universal Clipboard included: copying on the phone and pasting on the
/// Mac is what it is for.
enum Zwischenablage {
    static func kopiere(_ text: String) {
        UIPasteboard.general.string = text
    }
}
