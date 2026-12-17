import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// Breadcrumbs of the tab stacks and popping a tab back to its root.
extension AppModel {
    /// The levels above `route` in the collection's stack: "collection",
    /// then every page pushed before it. Each pops back to its level.
    func krumen(sammlung route: CollectionRoute) -> [Krume] {
        let i = collectionPath.lastIndex(of: route) ?? collectionPath.count
        var k = [Krume(String(localized: "collection")) { AppModel.shared.collectionPath = [] }]
        for (j, r) in collectionPath.prefix(i).enumerated() {
            k.append(Krume(name(r)) { AppModel.shared.collectionPath = Array(AppModel.shared.collectionPath.prefix(j + 1)) })
        }
        return k
    }

    /// The levels above `ziel` in the settings' stack.
    func krumen(einstellungen ziel: EinstellungsZiel) -> [Krume] {
        let i = settingsPath.lastIndex(of: ziel) ?? settingsPath.count
        var k = [Krume(String(localized: "settings")) { AppModel.shared.settingsPath = [] }]
        for (j, z) in settingsPath.prefix(i).enumerated() {
            k.append(Krume(name(z)) { AppModel.shared.settingsPath = Array(AppModel.shared.settingsPath.prefix(j + 1)) })
        }
        return k
    }

    /// The search tab's level above a hit.
    var krumenSuche: [Krume] {
        [Krume(String(localized: "search")) { AppModel.shared.suchPfad = [] }]
    }

    private func name(_ r: CollectionRoute) -> String {
        switch r {
        case .stand: String(localized: "status")
        case .recording(let id): recordings.first { $0.id == id }?.displayTitle ?? String(localized: "recording")
        case .geraet(let device): allNodes.first { $0.device == device }?.name ?? "pc"
        }
    }

    private func name(_ z: EinstellungsZiel) -> String {
        switch z {
        case .seite(let s): "\(s.nummer) \(s.titel)"
        case .geraet(let device): allNodes.first { $0.device == device }?.name ?? "pc"
        case .konflikte: String(localized: "conflicts")
        }
    }

    /// The active tab was tapped again: back to its first page.
    func zurWurzel(_ tab: AppTab) {
        switch tab {
        case .collection: collectionPath = []
        case .settings: settingsPath = []
        case .search: suchPfad = []
        case .record: break
        }
    }
}
