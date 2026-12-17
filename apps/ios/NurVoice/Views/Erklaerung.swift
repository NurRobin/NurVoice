import NurVoiceKit

/// The short explanations behind the (i) next to settings and terms.
/// They are only shown on demand, never as text on a page.
enum Erklaerung {
    static var konflikte: String { String(localized: "If the same note was changed on two devices at once, both versions are kept. Here you choose which one counts.") }
    static var abgleich: String { String(localized: "Syncs titles, notes, tags and transcripts with the PC. This also happens by itself when the app opens.") }
    static var zertifikat: String { String(localized: "The PC’s fingerprint from pairing. The iPhone only talks to the PC that shows it.") }
    static var iroh: String { String(localized: "Encrypted direct connection to the PC, also on the go. If no direct way works, a relay helps to connect; it cannot read anything.") }
    static var bruecke: String { String(localized: "If no direct way to the PC works, the iPhone leaves the recording at Connect, and the PC picks it up there. It is end-to-end encrypted as on every way; Connect only sees encrypted data.") }
    static var modus: String { String(localized: "Solo: hold for a snippet, tap for a long note. Conversation: tap starts and stops, a PC can join as a second microphone.") }
    static var vorab: String { String(localized: "Right after recording, the iPhone writes a quick draft itself. The more accurate version from the PC replaces it as soon as it arrives. Nothing leaves the iPhone for this.") }
    static var wartendeUploads: String { String(localized: "Copies of the recordings that still have to go to the PC. They disappear as soon as the PC has them.") }
    static var nurHier: String { String(localized: "Audio that has not reached a PC yet. It is never freed before it is safe on the PC.") }
    static var freigebbar: String { String(localized: "Audio that is safe on the PC and transcribed. The recording and its text stay, only the sound file goes; playback then comes from the PC.") }
    static var funkmikrofon: String { String(localized: "The iPhone becomes a microphone at the PC: what you say, the PC transcribes right away, directly into its clipboard if you like.") }
    static var zweitesMikrofon: String { String(localized: "The iPhone records a second track for a conversation the PC records. Both tracks are transcribed together.") }

    // MARK: switches of the introduction (and pages 03 and 08)

    static var nurWlan: String { String(localized: "Recordings only go to the PC on Wi-Fi. If this is off, they may also go over cellular, up to the limit in 03 transfer (default 50 MB per recording).") }
    static var mobilfunkGrenze: String { String(localized: "Larger recordings wait for Wi-Fi. You can still send urgent ones right away from the collection.") }
    static var connect: String { String(localized: "NurVoice Connect steps in when iPhone and PC don’t find each other directly: wake-ups, relay and the bridge. Without an entry, the server the PC handed over when pairing applies. If you host it yourself, enter your address here.") }
    static var meldungen: String { String(localized: "Through Connect, the PC reports when a transcript is ready and wakes the app for the upload. Connect only learns a random identifier, no content.") }
    static var relay: String { String(localized: "Helps to set up the encrypted iroh connection when iPhone and PC can’t reach each other directly. It only forwards encrypted packets.") }
    static var weg: String { String(localized: "Home network: iPhone and PC on the same network. Address: via an entered URL. Direct: encrypted iroh connection from device to device. Relay: the same connection, brokered by a relay. Bridge: left at Connect, the PC picks it up. All ways are encrypted.") }
    static var kiZusammenfassung: String { String(localized: "The language model on your PC writes the overview, tasks and open questions. Whether, and with which model, you set on the PC. The iPhone sends nothing to outside services for this.") }
    static var fremderRechner: String { String(localized: "Its operator sees sound and text while a job is processed.") }
    /// The cloud's (i): who computes (the grant's processor), what is kept.
    /// The beta machine keeps its own wording.
    static func cloud(processor: String?) -> String {
        guard let processor, processor.lowercased() != "media" else {
            return String(localized: "Free in the test phase, it costs later. During the beta the machine stands at the developer’s home. The audio leaves this iPhone encrypted and waits at the go-between for up to 72 hours, stored in plain text nowhere. While it is processed, the machine sees sound and text in its memory. The result waits encrypted at the go-between for up to 72 hours until the iPhone picks it up. Texts stay on your devices only. Turning it on is your consent.")
        }
        let name = CloudProcessor.name(processor)
        return String(localized: "\(name) processes the audio. It is not stored there; sound and text are only in memory while it is processed. The audio leaves this iPhone encrypted and waits at the go-between for up to 72 hours. The result waits there encrypted for up to 72 hours until the iPhone picks it up. Texts stay on your devices only. Turning it on is your consent.")
    }

    /// Before the purchase.
    static func kauf(processor: String?) -> String {
        let name = processor.map(CloudProcessor.name) ?? "–"
        return String(localized: "\(name) processes the audio. It is not stored there; sound and text are only in memory while it is processed.")
    }

    /// The question when the processor changed.
    static func zustimmung(processor: String) -> String {
        let name = CloudProcessor.name(processor)
        return String(localized: "\(name) processes the audio from now on. It is not stored there; sound and text are only in memory while it is processed.")
    }
    static var backup: String { String(localized: "Puts only the text database into the iPhone backup, never audio or keys. After a restore this iPhone gets a new device id and has to be paired with the PC again.") }
    static var haptik: String { String(localized: "Tangible feedback for keys, wheel and recording, like the sounds on the PC.") }
}
