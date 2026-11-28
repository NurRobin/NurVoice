import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// The recorder's two modes (the function keys SOLO | CONVERSATION).
enum RekorderModus: String, Hashable, CaseIterable {
    case solo, gespraech

    var titel: String {
        switch self {
        case .solo: "solo"
        case .gespraech: String(localized: "conversation")
        }
    }
}

/// The microphones of a conversation, as lanes of the multitrack display:
/// lane 1 is this iPhone, further lanes are added devices. Today a PC can
/// be added (the existing second microphone: the PC records the
/// conversation, the phone's take joins it as its own track after sync).
/// The lane names are the user's own words ("ich", "anna"), kept per lane.
enum Spuren {
    /// The device id of the PC added as microphone 2, empty for none.
    static let pcSchluessel = "gespraechPC"
    static let namenSchluessel = "spurNamen"
    static let iphone = "iphone"

    static func namen() -> [String: String] {
        guard let d = UserDefaults.standard.data(forKey: namenSchluessel),
              let n = try? JSONDecoder().decode([String: String].self, from: d) else { return [:] }
        return n
    }

    static func setze(_ name: String, fuer spur: String) {
        var n = namen()
        let t = name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        n[spur] = t.isEmpty ? nil : String(t.prefix(16))
        if let d = try? JSONEncoder().encode(n) { UserDefaults.standard.set(d, forKey: namenSchluessel) }
    }
}

extension AppModel {
    /// Whether a PC can take part right now, as LED and word.
    func mikroZustand(_ node: PairedNode) -> (led: Led.Farbe, wort: String) {
        if node.active, route != nil { return (.gruen, String(localized: "ready")) }
        if node.active, let p = routeProblem { return (p.key.needsPairing ? .signal : .gelb, p.key.title.lowercased()) }
        return (.aus, String(localized: "not connected"))
    }
}

/// "+ MIC": the user's own devices that can join a conversation as a
/// microphone, each with its LED. PCs come from the pairings; other
/// iPhones and inviting people are not there yet.
struct MikroWahl: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @AppStorage(Spuren.pcSchluessel) private var pc = ""

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    Abschnitt("pc")
                    if model.zwischenablagePCs.isEmpty {
                        EZeile(String(localized: "no pc paired")) {
                            Taste(String(localized: "pair")) {
                                dismiss()
                                model.showPairing = true
                            }
                        }
                    }
                    ForEach(model.zwischenablagePCs, id: \.device) { node in
                        let z = model.mikroZustand(node)
                        Button {
                            pc = node.device
                            dismiss()
                        } label: {
                            EZeile(node.name) {
                                HStack(spacing: 10) {
                                    Zustand(z.led, z.wort, tinte: z.led == .gruen)
                                    Image(systemName: pc == node.device ? "checkmark" : "plus")
                                        .font(.system(size: 13, weight: .semibold))
                                        .foregroundStyle(T.ink)
                                }
                            }
                        }
                        .buttonStyle(.zeile)
                        .accessibilityAddTraits(pc == node.device ? [.isSelected] : [])
                    }
                    Abschnitt(String(localized: "later")).padding(.top, T.Raum.abschnitt)
                    EZeile(String(localized: "other iphone")) { Zustand(.aus, String(localized: "soon")) }
                        .opacity(0.5)
                    EZeile(String(localized: "invite people")) { Zustand(.aus, String(localized: "soon")) }
                        .opacity(0.5)
                }
                .padding(.horizontal, T.Raum.rand)
                .padding(.top, 8)
            }
            .background(T.paper)
            .navigationTitle("mic.")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(role: .close) { dismiss() }
                }
            }
        }
        .presentationDetents([.medium])
    }
}
