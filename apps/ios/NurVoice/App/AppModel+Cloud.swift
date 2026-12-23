import Foundation
import NurVoiceKit

/// The cloud switch and where the cloud stands, as the views read it.
struct CloudSnapshot: Equatable {
    var enabled = false
    var state = CloudStateKey.off
    /// `beta`, `trial`, `subscription` ... of the stored approval.
    var grantClass: String?
    /// Who computes for it (`groq`, `media`).
    var processor: String?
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

    /// Why the cloud may be used here.
    var cloudAccess: CloudAccess {
        CloudAccess(entitled: store.entitled, grantClass: cloud.grantClass, hasApproval: cloud.processor != nil,
                    testFlight: ausTestFlight)
    }

    /// The switch cannot be turned on: no subscription, or the cloud does not
    /// work here at all. One that is on stays the user's to turn off.
    var cloudGesperrt: Bool {
        cloudLine.kind == .unavailable || !cloud.enabled && cloudAccess == .none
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
        let raw = try? core.cloudState()
        let state = raw?.key ?? .off
        var grantClass: String?
        switch raw {
        case .valid(_, let c), .expiresSoon(_, let c): grantClass = c
        default: break
        }
        let angemeldet = CloudGrantService.shared.registered
        if cloudAngemeldet != angemeldet { cloudAngemeldet = angemeldet }
        applyCloud(CloudSnapshot(enabled: enabled, state: state, grantClass: grantClass, processor: core.cloudProcessor()))
        askConsentIfNeeded()
    }

    /// The cloud switch. Turning it on is the user's consent (the first tap
    /// on "cloud", on the first screen or on the devices page, always with
    /// the text behind its (i) available): from then on audio of recordings
    /// without a paired PC goes to the cloud. Off: nothing new leaves the
    /// own devices.
    func setCloud(_ on: Bool) async {
        guard let core, cloudOffered else { return }
        if on { UserDefaults.standard.removeObject(forKey: "nvConsentAsked") }
        do {
            // the consent covers what the (i) names: the stored approval's
            // processor, else the beta text, which is about "media". Another
            // processor in the first approval is asked about, never taken.
            try core.setCloudEnabled(enabled: on, shownProcessor: on ? (cloud.processor ?? "media") : nil)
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

    /// Asks the gate for an approval when the core says it needs one, or
    /// when the store holds a subscription the approval does not show yet.
    /// Quiet: a run that cannot (no network, no App Attest) leaves the state
    /// as it is. Never from an extension.
    func renewCloudGrantIfNeeded() async {
        guard let core, cloudOffered, core.cloudEnabled() else {
            reloadCloud()
            return
        }
        if store.offered { await store.refreshEntitlement() }
        let state = (try? core.cloudState())?.key
        let upgrade = CloudWords.wantsUpgrade(entitled: store.entitled, grantClass: cloud.grantClass)
        guard state?.wantsGrant == true || upgrade else {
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

    /// The measured number of the cloud row, "1 min ≈ 2 s", the same as a
    /// PC's; nil while the switch is off.
    var cloudNumber: String? {
        guard cloud.enabled, let c = places.first(where: { $0.kind == .cloud }) else { return nil }
        return DeviceLine(name: "cloud", computeOnly: false, paired: true, reachable: c.reachable,
                          measuring: c.measuring, minuteSeconds: c.minuteS).number
    }

    // MARK: purchase

    /// The subscription the store offers, when the cloud is on and there is
    /// something to buy: no subscription is active and the approval has
    /// named its processor (the purchase text says who computes). Without
    /// any access the purchase comes first; who computes is then asked
    /// before anything is sent (`nachKauf`).
    var kaufAngebot: SubscriptionTerms? {
        guard cloudOffered else { return nil }
        guard cloudAccess == .none || cloud.enabled && cloud.processor != nil && cloudLine.canBuy else { return nil }
        return store.terms.first
    }

    /// The cloud row shows the subscription: bought, or to buy.
    var abonnementZeile: SubscriptionTerms? {
        guard cloudOffered, cloudAccess == .none || cloud.enabled && cloudLine.isOn else { return nil }
        return store.terms.first
    }

    var kaufMoeglich: Bool { kaufAngebot != nil && !store.entitled }

    /// Starts the purchase of the offered subscription. Nothing happens
    /// when the store says no or the person backs out.
    func kaufen() async {
        guard let id = kaufAngebot?.productID else { return }
        // the processor the sheet names right now: the one the purchase agrees to
        let shown = cloud.processor
        switch await store.purchase(id) {
        case .purchased: await nachKauf(shown: shown)
        case .pending, .cancelled: break
        case .failed(let message): toast = message
        }
    }

    /// A purchase is the consent: a new approval at once (the gate reads the
    /// transaction), the processor in it agreed to, and the jobs that waited
    /// go on by themselves. Only the processor the purchase sheet showed is
    /// agreed to: when the new approval names another, the consent question
    /// is asked instead.
    func nachKauf(shown: String?) async {
        guard let core else { return }
        if !core.cloudEnabled() { try? core.setCloudEnabled(enabled: true, shownProcessor: shown) }
        _ = await CloudGrantService.shared.obtain(core: core)
        showPurchase = false
        if let shown, (try? core.cloudConsentAccept(processor: shown)) != nil {
            // agreed to what the sheet named
        } else if let now = core.cloudProcessor() {
            consentFrage = now
        }
        reloadCloud()
        reloadQueue()
        await pump()
    }

    /// The store reported a transaction (a purchase on another device, a
    /// renewal, a refund): the approval is asked for again.
    func storeChanged() async {
        guard let core, cloudOffered, core.cloudEnabled() else { return }
        _ = await CloudGrantService.shared.obtain(core: core)
        reloadCloud()
        reloadQueue()
        await pump()
    }

    /// Wires the store: loads its products and watches its updates.
    func startStore() {
        #if DEBUG
        if SampleData.active != nil { return }
        #endif
        if cloudOffered { Task { ausTestFlight = await SubscriptionStore.fromTestFlight() } }
        guard store.offered else { return }
        store.onChange = { [weak self] in await self?.storeChanged() }
        store.observe()
        Task { await store.load() }
    }

    // MARK: forget

    /// "delete my data on the server": the gate drops what it keeps for this
    /// installation, then the phone forgets its approval and the switch goes
    /// off, so nothing registers it anew by itself.
    func vergessen() async {
        guard let core, !vergisst else { return }
        vergisst = true
        defer { vergisst = false }
        guard await CloudGrantService.shared.forget(core: core) else {
            toast = String(localized: "could not reach the server.")
            return
        }
        try? core.setCloudEnabled(enabled: false, shownProcessor: nil)
        reloadCloud()
        reloadQueue()
        toast = String(localized: "deleted on the server.")
    }

    // MARK: processor consent

    /// The approval names another processor than the one agreed to. Asked
    /// once per processor; "not now" leaves the jobs waiting with the
    /// question one tap away in their row.
    func askConsentIfNeeded() {
        guard case .needsConsent(let processor) = cloud.state, consentFrage == nil else { return }
        let key = "nvConsentAsked"
        guard UserDefaults.standard.string(forKey: key) != processor else { return }
        UserDefaults.standard.set(processor, forKey: key)
        consentFrage = processor
    }

    /// The person agrees to the processor the approval names.
    func zustimmen() {
        let shown = consentFrage
        consentFrage = nil
        guard let core, let shown else { return }
        do {
            _ = try core.cloudConsentAccept(processor: shown)
        } catch {
            toast = userMessage(error)
        }
        reloadCloud()
        reloadQueue()
        Task { await pump() }
    }

    // MARK: device backup

    /// Puts the backup switch (Settings › storage, `DeviceRestore.switchKey`)
    /// into the files' marks. Does nothing while preferences cannot be read.
    func applyBackupPolicy() {
        guard let on = DeviceRestore.backupOn else { return }
        CoreHost.applyBackupPolicy(AppGroup.coreDirectory, databaseInBackup: on)
    }
}
