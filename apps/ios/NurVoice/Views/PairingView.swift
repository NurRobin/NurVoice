import AVFoundation
import Combine
import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import UserNotifications

/// The pairing sheet (`.large`): the modem, step by step.
struct PairingSheet: View {
    let initialCode: String?

    var body: some View {
        NavigationStack { PairingView(initialCode: initialCode) }
            .presentationDetents([.large])
    }
}

/// Pairing with a node as the modem: the display says what it sees (the
/// camera, then the PC's name and the code big, then LINK OK) and the lamp
/// row POWER · CAMERA · CODE · LINK · VERIFIED lights up step by step; a
/// failure turns the lamp where it hung orange. Four steps: scan the QR
/// code the PC shows (or type the code), compare the code with the PC's,
/// say whose machine it is (the machine's own word only preselects), then
/// the notification permission. The ticket carries the addresses,
/// the certificate fingerprint, the iroh id and a one-time code the core
/// trades at the PC for this phone's own token; no account is involved.
struct PairingView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @Environment(\.haptikAn) private var haptikAn
    @Environment(\.dynamicTypeSize) private var typeSize
    let initialCode: String?

    enum Schritt: Int { case scannen = 0, vergleichen, zuordnung, mitteilungen, fertig }
    private static let schritte = 4

    @State private var schritt = Self.ersterSchritt
    @State private var code = ""
    @State private var preview: PairedNode?
    @State private var paired: PairedNode?
    /// The answer to "whose machine?"; the node's word preselects it.
    @State private var zuordnung: Ownership = .unasked
    @State private var error: String?
    /// The lamp where the last attempt failed.
    @State private var fehlerBei: ModemLampen.Stand?
    @State private var pairing = false
    /// The PC turned the code down, maybe because this device was removed:
    /// a new identity lets it in with the same code.
    @State private var erneuerbar = false
    @State private var erneuern = false
    @State private var details = false
    @State private var eingeben = false
    @State private var kameraVerweigert = false
    /// Why the camera shows no picture right now.
    @State private var kameraAus: QRScannerView.Ausfall?

    /// The code on the table came with a `nurvoice://pair/` link (a web
    /// page, another app, a QR code read by the camera app), not from this
    /// sheet's own scanner or field: nobody saw where it was shown.
    private var vonLink: Bool {
        guard let c = initialCode else { return false }
        return code == c
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                Display { anzeige }
                    .frame(height: 176)
                Lampenreihe(lampen)
                switch schritt {
                case .scannen: scannen
                case .vergleichen: vergleichen
                case .zuordnung: zuordnen
                case .mitteilungen, .fertig: EmptyView()
                }
            }
            .padding(.horizontal, T.Raum.rand)
            .padding(.top, 4)
            .padding(.bottom, 16)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .safeAreaInset(edge: .bottom) { unten }
        .background(T.canvas)
        .interactiveDismissDisabled(pairing)
        .alert("Renew this device?", isPresented: $erneuern) {
            Button("Cancel", role: .cancel) {}
            Button("Renew", role: .destructive) { erneuere() }
        } message: {
            Text("\(model.schwarm.first(where: \.local)?.name ?? UIDevice.current.name) gets a new identity and has to be paired again. The recordings stay.")
        }
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(role: .close) { dismiss() }
                    .disabled(pairing)
            }
            ToolbarItem(placement: .topBarTrailing) {
                let gesamt = Self.schritte
                let n = min(schritt.rawValue, gesamt - 1)
                HStack(spacing: 10) {
                    Band(fertig: n, jetzt: schritt == .fertig ? nil : n, gesamt: gesamt)
                    Anzeige("\(n + 1)/\(gesamt)", .s, farbe: T.muted,
                            gesprochen: String(localized: "Step \(n + 1) of \(gesamt)"))
                }
                .padding(.horizontal, 6)
            }
            .sharedBackgroundVisibility(.hidden)
        }
        .onAppear {
            kameraVerweigert = [.denied, .restricted].contains(AVCaptureDevice.authorizationStatus(for: .video))
            #if DEBUG
            if SampleData.active == .scannen {
                kameraVerweigert = false
                kameraAus = .nurVollbild
            }
            if SampleData.active == .koppelnEntfernt, preview == nil {
                preview = SampleData.node
                gescheitert(MobileError.CodeRejected(renew: true))
            }
            if SampleData.active == .koppeln, preview == nil {
                preview = SampleData.node
                schritt = .vergleichen
            }
            if SampleData.active == .gekoppelt {
                paired = SampleData.node
                schritt = .fertig
            }
            if SampleData.active == .zuordnung {
                var node = SampleData.node
                node.own = nil
                paired = node
                zuordnung = Ownership.suggested(claimsOwn: node.claimsOwn)
                schritt = .zuordnung
            }
            #endif
            if let c = initialCode, preview == nil {
                code = c
                check()
            }
        }
    }

    private static var ersterSchritt: Schritt {
        #if DEBUG
        if SampleData.active == .koppeln || SampleData.active == .koppelnEntfernt { return .vergleichen }
        if SampleData.active == .gekoppelt { return .fertig }
        if SampleData.active == .zuordnung { return .zuordnung }
        #endif
        return .scannen
    }

    // MARK: display and lamps

    private var lampen: [Lampe] {
        switch schritt {
        case .scannen:
            if ohneKamera { return ModemLampen.reihe(an: .strom, fehlerBei: fehlerBei ?? .kamera) }
            return ModemLampen.reihe(an: .strom, wartet: fehlerBei == nil ? .kamera : nil, fehlerBei: fehlerBei)
        case .vergleichen:
            return ModemLampen.reihe(an: .code, wartet: fehlerBei == nil ? .link : nil, fehlerBei: fehlerBei)
        case .zuordnung, .mitteilungen, .fertig:
            return ModemLampen.reihe(an: .geprueft)
        }
    }

    @ViewBuilder
    private var anzeige: some View {
        VStack(alignment: .leading, spacing: 0) {
            ModemKopf()
            Spacer(minLength: 6)
            switch schritt {
            case .scannen:
                if let error {
                    PagerZeile(String(localized: "no link"), groesse: 34, farbe: T.signal)
                    fehlerText(error)
                } else {
                    PagerZeile(ohneKamera ? "code?" : String(localized: "scanning"), groesse: 40, cursor: true)
                    Beschriftung(ohneKamera ? String(localized: "camera off") : String(localized: "qr code at the pc"),
                                 farbe: T.ink)
                        .padding(.top, 8)
                }
            case .vergleichen:
                if let node = preview {
                    PagerZeile(node.name, groesse: 22)
                    if node.computeOnly {
                        Beschriftung(String(localized: "computes only"), farbe: T.ink).padding(.top, 4)
                    }
                    if let fp = node.tlsSha256, let g = Self.gruppen(fp) {
                        VStack(alignment: .leading, spacing: 0) {
                            Text(verbatim: "\(g[0]) \(g[1])")
                            Text(verbatim: "\(g[2]) \(g[3])")
                        }
                        .font(.custom(Schrift.doto, size: 34, relativeTo: .title))
                        .foregroundStyle(T.gelb)
                        .lineLimit(1)
                        .minimumScaleFactor(0.6)
                        .padding(.top, 4)
                        .dynamicTypeSize(...DynamicTypeSize.accessibility1)
                        .accessibilityElement(children: .ignore)
                        .accessibilityLabel(String(localized: "Verification code \(g.joined().map { String($0) }.joined(separator: " "))"))
                    } else {
                        Beschriftung(String(localized: "no certificate · iroh"), farbe: T.ink).padding(.top, 8)
                    }
                    if let error {
                        fehlerText(error)
                    } else {
                        Beschriftung(String(localized: "same code at the pc?"), farbe: T.ink)
                            .padding(.top, 8)
                            .accessibilityAddTraits(.isHeader)
                    }
                }
            case .zuordnung:
                PagerZeile(paired?.name ?? "pc", groesse: 22)
                Beschriftung(String(localized: "whose machine?"), farbe: T.ink)
                    .padding(.top, 8)
                    .accessibilityAddTraits(.isHeader)
            case .mitteilungen, .fertig:
                PagerZeile("link ok", groesse: 46, farbe: T.gruen)
                Beschriftung("\(paired?.name ?? "pc") · \(model.route?.wort ?? String(localized: "paired"))", farbe: T.ink)
                    .padding(.top, 10)
            }
            Spacer(minLength: 6)
        }
    }

    private func fehlerText(_ text: String) -> some View {
        Text(text)
            .nvStil(.fein)
            .foregroundStyle(T.signal)
            .lineLimit(3)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.top, 6)
    }

    // MARK: step 1: scan

    private var ohneKamera: Bool { kameraVerweigert || kameraAus != nil }

    private var scannen: some View {
        VStack(alignment: .leading, spacing: 10) {
            if kameraVerweigert {
                Taste(String(localized: "allow camera"), breit: true) {
                    if let url = URL(string: UIApplication.openSettingsURLString) {
                        UIApplication.shared.open(url)
                    }
                }
            } else {
                QRScannerView { scanned in
                    code = scanned
                    check()
                } onAusfall: { ausfall in
                    kameraAus = ausfall
                    // the field stays when the camera comes back meanwhile
                    if ausfall != nil { eingeben = true }
                }
                // without a picture the field below has to fit on an iPad's sheet
                .frame(height: kameraAus == nil || typeSize.isAccessibilitySize ? 220 : 110)
                .accessibilityLabel("Camera for the QR code")
                .accessibilityHidden(kameraAus != nil)
                .overlay {
                    if let kameraAus {
                        Text(kameraAus.text)
                            .nvStil(.fein)
                            .foregroundStyle(.white)
                            .multilineTextAlignment(.center)
                            .padding(T.Raum.x4)
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                            .background(.black)
                    }
                }
                .clipShape(RoundedRectangle(cornerRadius: T.Radius.karte))
                .overlay(RoundedRectangle(cornerRadius: T.Radius.karte).strokeBorder(T.ink, lineWidth: 1))
            }
            if eingeben || ohneKamera {
                TextField("NV1…", text: $code, axis: .vertical)
                    .textInputAutocapitalization(.characters)
                    .autocorrectionDisabled()
                    .font(.body.monospaced())
                    .foregroundStyle(T.ink)
                    .padding(.vertical, 12)
                    .overlay(alignment: .bottom) { Linie() }
                    .onSubmit { check() }
                Taste(String(localized: "check")) { check() }
                    .disabled(!PairingCode.looksLikeTicket(code))
            } else {
                Button("enter code") { withAnimation(T.kurve(T.dauer)) { eingeben = true } }
                    .buttonStyle(.textknopf)
            }
        }
    }

    // MARK: step 2: compare

    @ViewBuilder
    private var vergleichen: some View {
        if let node = preview {
            VStack(alignment: .leading, spacing: 0) {
                if vonLink {
                    Beschriftung(String(localized: "link from outside · check the code at the pc"), farbe: T.signal)
                        .frame(minHeight: T.treffer, alignment: .leading)
                        .accessibilityLabel("This code came through a link from outside. Only pair if the PC shows the same code.")
                }
                Button {
                    withAnimation(T.kurve(T.dauer)) { details.toggle() }
                } label: {
                    HStack(spacing: 6) {
                        Beschriftung("details", farbe: T.ink)
                        Image(systemName: details ? "arrowtriangle.up.fill" : "arrowtriangle.down.fill")
                            .font(.system(size: 6))
                            .foregroundStyle(T.ink)
                        Spacer()
                        Beschriftung(rollen(node))
                    }
                    .frame(minHeight: T.treffer)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityValue(details ? "open" : "closed")
                if details {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(node.addrs, id: \.self) { detailZeile(String(localized: "address"), $0) }
                        if let fp = node.tlsSha256 { detailZeile(String(localized: "certificate"), Fingerprint.normalize(fp) ?? fp) }
                        if let id = node.irohId { detailZeile("iroh", id) }
                        detailZeile(String(localized: "bridge"), node.bridge ? String(localized: "yes") : String(localized: "no"))
                    }
                    .transition(.opacity)
                }
            }
        }
    }

    // MARK: step 3: whose machine

    /// "my pc" or "someone else's machine". What the machine says of itself
    /// only preselects; nothing is sent to it before this is answered.
    private var zuordnen: some View {
        ZuordnungsWahl(titel: String(localized: "whose machine?"), auswahl: $zuordnung)
            .padding(.top, 4)
    }

    private func detailZeile(_ label: String, _ wert: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Beschriftung(label)
            Text(verbatim: wert)
                .font(.footnote.monospaced())
                .foregroundStyle(T.muted)
                .textSelection(.enabled)
        }
        .accessibilityElement(children: .combine)
    }

    // MARK: keys at the bottom

    @ViewBuilder
    private var unten: some View {
        VStack(spacing: 6) {
            switch schritt {
            case .scannen:
                EmptyView()
            case .vergleichen:
                if erneuerbar {
                    Taste(String(localized: "renew device"), art: .primary, breit: true, hoehe: 47) { erneuern = true }
                    Button("scan again") { zurueck() }
                        .buttonStyle(.textknopf)
                } else {
                    Taste(pairing ? String(localized: "pairing …") : String(localized: "pair"), art: .primary, breit: true,
                          hoehe: 47) { pair() }
                        .disabled(pairing)
                    Button("code doesn’t match") { verwerfen() }
                        .buttonStyle(.textknopf(.warnung))
                        .disabled(pairing)
                }
            case .zuordnung:
                Taste(pairing ? String(localized: "pairing …") : String(localized: "continue"), art: .primary, breit: true,
                      hoehe: 47) { antworten() }
                    .disabled(zuordnung == .unasked || pairing)
            case .mitteilungen:
                Taste(String(localized: "allow notifications"), art: .primary, breit: true, hoehe: 47) {
                    Task {
                        await model.requestNotifications()
                        weiter(.fertig)
                    }
                }
                Button("later") { weiter(.fertig) }
                    .buttonStyle(.textknopf(.leise))
            case .fertig:
                Taste(String(localized: "record"), art: .primary, led: Led(.aus), breit: true, hoehe: 47) {
                    model.tab = .record
                    dismiss()
                }
            }
        }
        .padding(.horizontal, T.Raum.rand)
        .padding(.top, 8)
        // the sheet of an iPad ends without a safe area below the key
        .padding(.bottom, UIDevice.current.userInterfaceIdiom == .pad ? T.Raum.x4 : 0)
        .background(T.canvas)
    }

    // MARK: actions

    private func weiter(_ s: Schritt) {
        withAnimation(T.kurve(T.dauer)) { schritt = s }
    }

    private func melde(_ h: Haptik) {
        HaptikGeber.shared.spiele(h, an: haptikAn)
    }

    private func check() {
        error = nil
        fehlerBei = nil
        guard PairingCode.looksLikeTicket(code) else {
            error = String(localized: "This is not a NurVoice pairing code.")
            fehlerBei = .kamera
            melde(.fehler)
            return
        }
        // a link may only bring a one-time code, which the PC itself has to
        // take; a ready token would pair with a node nobody is sitting at
        if vonLink, PairingCode.carriesToken(code) {
            code = ""
            error = String(localized: "This link pairs without the PC. Scan the QR code directly at the PC.")
            fehlerBei = .code
            melde(.fehler)
            return
        }
        do {
            preview = try previewPairing(code: code)
            // from a link: addresses and certificate in sight at once
            details = vonLink
            weiter(.vergleichen)
        } catch {
            self.error = userMessage(error)
            fehlerBei = .code
            melde(.fehler)
        }
    }

    /// The codes differ: nothing is paired, back to scanning.
    private func verwerfen() {
        zurueck(String(localized: "Not paired: the code doesn’t match. Scan the QR code directly at the PC again."))
        melde(.fehler)
    }

    /// Back to scanning; the code on the table is done with.
    private func zurueck(_ grund: String? = nil) {
        preview = nil
        code = ""
        erneuerbar = false
        error = grund
        fehlerBei = grund == nil ? nil : .code
        weiter(.scannen)
    }

    private func gescheitert(_ e: Error) {
        if case MobileError.CodeRejected(let renew) = e {
            // no use to send the same code again as it is
            guard renew else { return zurueck(userMessage(e)) }
            erneuerbar = true
        }
        error = userMessage(e)
        fehlerBei = .link
    }

    /// A new identity, then the same code once more: a PC does not use up
    /// the code of a removed device.
    private func erneuere() {
        pairing = true
        erneuerbar = false
        error = nil
        Task {
            if let grund = await model.erneuereGeraet() {
                pairing = false
                erneuerbar = true
                error = grund
                melde(.fehler)
            } else {
                pair()
            }
        }
    }

    private func pair() {
        pairing = true
        error = nil
        fehlerBei = nil
        Task {
            defer { pairing = false }
            switch await model.pair(code: code, askNotifications: false) {
            case .success(let node):
                paired = node
                // a PC paired before keeps the answer it has; a new one is asked
                if node.own != nil {
                    zuordnung = Ownership(own: node.own)
                    await antwortenUndWeiter(node)
                } else {
                    zuordnung = Ownership.suggested(claimsOwn: node.claimsOwn)
                    weiter(.zuordnung)
                }
            case .failure(let e):
                gescheitert(e)
                melde(.fehler)
            }
        }
    }

    private func antworten() {
        guard let node = paired, zuordnung != .unasked else { return }
        pairing = true
        Task {
            defer { pairing = false }
            await antwortenUndWeiter(node)
        }
    }

    private func antwortenUndWeiter(_ node: PairedNode) async {
        await model.setOwnership(node.device, zuordnung, introduce: true)
        let status = await UNUserNotificationCenter.current().notificationSettings().authorizationStatus
        weiter(status == .notDetermined ? .mitteilungen : .fertig)
    }

    private func rollen(_ node: PairedNode) -> String {
        var teile = node.roles.map { r -> String in
            switch r {
            case .collection: String(localized: "collection")
            case .compute: String(localized: "computer")
            case .router: String(localized: "router")
            }
        }
        if node.irohId != nil { teile.append("iroh") }
        if node.bridge { teile.append(String(localized: "bridge")) }
        return teile.joined(separator: " · ")
    }

    /// The first 16 digits of the certificate fingerprint in four groups,
    /// capitals; the first two groups are the short form the PC shows.
    static func gruppen(_ fingerprint: String) -> [String]? {
        guard let hex = Fingerprint.normalize(fingerprint) else { return nil }
        let s = Array(hex.uppercased().prefix(16))
        return stride(from: 0, to: 16, by: 4).map { String(s[$0..<$0 + 4]) }
    }
}

/// Camera preview that reports the first QR code it reads.
struct QRScannerView: UIViewControllerRepresentable {
    /// Why there is no picture. The camera comes back by itself when the
    /// reason is gone.
    enum Ausfall {
        case keine
        /// An iPad that gives the camera only to an app that fills the screen.
        case nurVollbild

        var text: String {
            switch self {
            case .keine: String(localized: "Camera not available. Enter the code by hand.")
            case .nurVollbild: String(localized: "Camera only in full screen. Enlarge the window or enter the code by hand.")
            }
        }
    }

    let onCode: (String) -> Void
    /// `nil`: the picture is there (again).
    let onAusfall: (Ausfall?) -> Void

    func makeUIViewController(context: Context) -> ScannerController {
        let c = ScannerController()
        c.onCode = onCode
        c.onAusfall = onAusfall
        return c
    }

    func updateUIViewController(_ controller: ScannerController, context: Context) {}

    final class ScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
        var onCode: ((String) -> Void)?
        var onAusfall: ((Ausfall?) -> Void)?
        private let session = AVCaptureSession()
        private var preview: AVCaptureVideoPreviewLayer?
        private var drehung: AVCaptureDevice.RotationCoordinator?
        private var beobachtet: Set<AnyCancellable> = []
        private var reported = false
        private static let sessionQueue = DispatchQueue(label: "nurvoice.camera")

        /// The capture session starts and stops on its own queue (both block).
        private struct SessionRef: @unchecked Sendable { let session: AVCaptureSession }

        override func viewDidLoad() {
            super.viewDidLoad()
            view.backgroundColor = .black
            Task { await setUp() }
        }

        private func setUp() async {
            #if DEBUG
            // no permission prompt over a scene
            if SampleData.active != nil { return }
            #endif
            guard await AVCaptureDevice.requestAccess(for: .video),
                  let camera = AVCaptureDevice.default(for: .video),
                  let input = try? AVCaptureDeviceInput(device: camera),
                  session.canAddInput(input) else {
                onAusfall?(.keine)
                return
            }
            session.addInput(input)
            // beside another app, on the iPads that can
            if session.isMultitaskingCameraAccessSupported { session.isMultitaskingCameraAccessEnabled = true }
            let output = AVCaptureMetadataOutput()
            guard session.canAddOutput(output) else {
                onAusfall?(.keine)
                return
            }
            session.addOutput(output)
            output.setMetadataObjectsDelegate(self, queue: .main)
            output.metadataObjectTypes = [.qr]
            let layer = AVCaptureVideoPreviewLayer(session: session)
            layer.videoGravity = .resizeAspectFill
            layer.frame = view.bounds
            view.layer.addSublayer(layer)
            preview = layer
            drehe(layer, camera)
            beobachteAusfall()
            // an earlier scanner of this sheet may have reported a failure;
            // one that still holds comes again with the start
            onAusfall?(nil)
            let s = SessionRef(session: session)
            Self.sessionQueue.async { s.session.startRunning() }
        }

        /// The picture stays upright however the iPad is held.
        private func drehe(_ layer: AVCaptureVideoPreviewLayer, _ camera: AVCaptureDevice) {
            let d = AVCaptureDevice.RotationCoordinator(device: camera, previewLayer: layer)
            drehung = d
            d.publisher(for: \.videoRotationAngleForHorizonLevelPreview, options: [.initial, .new])
                .receive(on: DispatchQueue.main)
                .sink { [weak layer] winkel in
                    guard let c = layer?.connection, c.isVideoRotationAngleSupported(winkel) else { return }
                    c.videoRotationAngle = winkel
                }
                .store(in: &beobachtet)
        }

        private func beobachteAusfall() {
            let mitte = NotificationCenter.default
            mitte.publisher(for: AVCaptureSession.wasInterruptedNotification, object: session)
                .compactMap { $0.userInfo?[AVCaptureSessionInterruptionReasonKey] as? Int }
                .compactMap(AVCaptureSession.InterruptionReason.init(rawValue:))
                .receive(on: DispatchQueue.main)
                .sink { [weak self] grund in
                    switch grund {
                    // the app itself is out of sight, it goes on when it is back
                    case .videoDeviceNotAvailableInBackground: break
                    case .videoDeviceNotAvailableWithMultipleForegroundApps: self?.onAusfall?(.nurVollbild)
                    default: self?.onAusfall?(.keine)
                    }
                }
                .store(in: &beobachtet)
            mitte.publisher(for: AVCaptureSession.interruptionEndedNotification, object: session)
                .receive(on: DispatchQueue.main)
                .sink { [weak self] _ in self?.onAusfall?(nil) }
                .store(in: &beobachtet)
        }

        override func viewDidLayoutSubviews() {
            super.viewDidLayoutSubviews()
            preview?.frame = view.bounds
        }

        override func viewWillDisappear(_ animated: Bool) {
            super.viewWillDisappear(animated)
            let s = SessionRef(session: session)
            Self.sessionQueue.async { s.session.stopRunning() }
        }

        nonisolated func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject],
                                        from connection: AVCaptureConnection) {
            let value = objects.compactMap { ($0 as? AVMetadataMachineReadableCodeObject)?.stringValue }.first
            guard let value else { return }
            MainActor.assumeIsolated {
                guard !reported, PairingCode.looksLikeTicket(value) else { return }
                reported = true
                HaptikGeber.shared.spiele(.lampe, an: AppModel.shared.settings.haptics)
                onCode?(value)
            }
        }
    }
}
