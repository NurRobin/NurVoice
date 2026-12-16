import Foundation
import NurVoiceKit

/// The cloud switch and where the cloud stands, as the views read it.
struct CloudSnapshot: Equatable {
    var enabled = false
    var state = CloudStateKey.off
}

extension AppModel {
    /// This build has a cloud (its keys are set). The devices page shows
    /// the row then, "not available" where this phone cannot attest.
    var cloudOffered: Bool {
        #if DEBUG
        if SampleData.active != nil { return true }
        #endif
        return CloudConfig.isOffered
    }

    private var cloudAttestSupported: Bool {
        #if DEBUG
        if SampleData.active != nil { return true }
        #endif
        return CloudGrantService.isSupported
    }

    /// The first screen offers the cloud only where it can work.
    var cloudWaehlbar: Bool { cloudOffered && cloudAttestSupported }

    /// The devices page's row: one word and the switch's state.
    var cloudLine: CloudLine {
        CloudLine(state: cloud.state, enabled: cloud.enabled, attestSupported: cloudAttestSupported)
    }

    /// With no PC paired and the cloud on, the cloud is the way jobs take:
    /// the record screen and "status." name it instead of "no pc".
    var cloudIstWeg: Bool { nodes.isEmpty && cloudOffered && cloud.enabled && cloudLine.kind != .unavailable }

    func reloadCloud() {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        guard let core else { return }
        let enabled = core.cloudEnabled()
        let state = (try? core.cloudState())?.key ?? .off
        applyCloud(CloudSnapshot(enabled: enabled, state: state))
    }

    /// The cloud switch. Turning it on is the user's consent (the first tap
    /// on "cloud", on the first screen or on the devices page, always with
    /// the text behind its (i) available): from then on audio of recordings
    /// without a paired PC goes to the cloud. Off: nothing new leaves the
    /// own devices.
    func setCloud(_ on: Bool) async {
        guard let core, cloudOffered else { return }
        do {
            try core.setCloudEnabled(enabled: on)
        } catch {
            toast = userMessage(error)
            return
        }
        reloadCloud()
        guard on else {
            reloadQueue()
            return
        }
        await renewCloudGrantIfNeeded()
        reloadQueue()
        await pump()
    }

    /// Asks the gate for an approval when the core says it needs one. Quiet:
    /// a run that cannot (no network, no App Attest) leaves the state as it
    /// is. Never from an extension.
    func renewCloudGrantIfNeeded() async {
        guard let core, cloudOffered, core.cloudEnabled(),
              let state = (try? core.cloudState())?.key, state.wantsGrant else {
            reloadCloud()
            return
        }
        _ = await CloudGrantService.shared.obtain(core: core)
        reloadCloud()
        reloadQueue()
    }

    /// "try again" on an item that waits for the approval.
    func retryCloudGrant() {
        Task {
            await renewCloudGrantIfNeeded()
            await pump()
        }
    }

    /// Where the newest finished transcript of a recording was made: the
    /// PC's name or "cloud".
    func ort(of recording: String) -> String? {
        queue.filter { $0.recording == recording && ($0.stage == .transcribed || $0.stage == .summarized) }
            .max { $0.updatedMs < $1.updatedMs }?.origin
    }

    // MARK: device backup

    /// Puts the backup switch (Settings › storage, `DeviceRestore.switchKey`)
    /// into the files' marks. Does nothing while preferences cannot be read.
    func applyBackupPolicy() {
        guard let on = DeviceRestore.backupOn else { return }
        CoreHost.applyBackupPolicy(AppGroup.coreDirectory, databaseInBackup: on)
    }
}
