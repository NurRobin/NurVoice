import ActivityKit
import AVFoundation
import EventKit
import Foundation
import Observation
import UIKit
import UserNotifications

/// What the app may use, read fresh whenever the app comes to the front.
/// Only a refused microphone or refused notifications count as missing:
/// they are what the settings tab's badge shows. Camera, reminders and
/// Live Activities are listed with their state but never raise the badge.
@MainActor
@Observable
final class Erlaubnisse {
    enum Stand: Equatable {
        case erlaubt
        case fehlt
        /// Not asked yet; iOS asks on first use.
        case offen

        var wort: String {
            switch self {
            case .erlaubt: String(localized: "allowed")
            case .fehlt: String(localized: "missing")
            case .offen: String(localized: "not asked")
            }
        }
    }

    enum Art: String, CaseIterable, Identifiable {
        case mikrofon, mitteilungen, kamera, erinnerungen, liveActivities

        var id: String { rawValue }

        var name: String {
            switch self {
            case .mikrofon: String(localized: "microphone")
            case .mitteilungen: String(localized: "notifications")
            case .kamera: String(localized: "camera")
            case .erinnerungen: String(localized: "reminders")
            case .liveActivities: String(localized: "live activities")
            }
        }

        /// A refusal here raises the badge.
        var noetig: Bool { self == .mikrofon || self == .mitteilungen }
    }

    private(set) var staende: [Art: Stand] = [:]

    func stand(_ art: Art) -> Stand { staende[art] ?? .offen }

    /// Missing permissions the user has to give (the badge count).
    var fehlend: Int {
        Art.allCases.filter { $0.noetig && stand($0) == .fehlt }.count
    }

    func pruefen() async {
        #if DEBUG
        if SampleData.active != nil {
            staende = Dictionary(uniqueKeysWithValues: Art.allCases.map { ($0, .erlaubt) })
            staende[.mitteilungen] = .fehlt
            return
        }
        #endif
        var s: [Art: Stand] = [:]
        switch AVAudioApplication.shared.recordPermission {
        case .granted: s[.mikrofon] = .erlaubt
        case .denied: s[.mikrofon] = .fehlt
        default: s[.mikrofon] = .offen
        }
        switch await UNUserNotificationCenter.current().notificationSettings().authorizationStatus {
        case .authorized, .provisional, .ephemeral: s[.mitteilungen] = .erlaubt
        case .denied: s[.mitteilungen] = .fehlt
        default: s[.mitteilungen] = .offen
        }
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized: s[.kamera] = .erlaubt
        case .denied, .restricted: s[.kamera] = .fehlt
        default: s[.kamera] = .offen
        }
        switch EKEventStore.authorizationStatus(for: .reminder) {
        case .fullAccess: s[.erinnerungen] = .erlaubt
        case .denied, .restricted, .writeOnly: s[.erinnerungen] = .fehlt
        default: s[.erinnerungen] = .offen
        }
        s[.liveActivities] = ActivityAuthorizationInfo().areActivitiesEnabled ? .erlaubt : .fehlt
        if s != staende { staende = s }
    }

    /// Asks iOS while the user has not decided yet; otherwise only the
    /// system settings can change it, so those open.
    func anfragen(_ art: Art) async {
        guard stand(art) == .offen else { return Self.systemEinstellungen() }
        switch art {
        case .mikrofon: _ = await AVAudioApplication.requestRecordPermission()
        case .mitteilungen: await Notifier.requestPermission()
        case .kamera: _ = await AVCaptureDevice.requestAccess(for: .video)
        case .erinnerungen: _ = try? await EKEventStore().requestFullAccessToReminders()
        case .liveActivities: Self.systemEinstellungen()
        }
        await pruefen()
    }

    static func systemEinstellungen() {
        if let url = URL(string: UIApplication.openSettingsURLString) {
            UIApplication.shared.open(url)
        }
    }
}
