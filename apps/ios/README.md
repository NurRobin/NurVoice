# NurVoice for iOS

SwiftUI app (iOS 26, Swift 6) on top of the Rust core `crates/nurvoice-mobile`
(UniFFI bindings in `NurVoiceCore/`). The core keeps the archive, the queue,
sync and pairing; the app records, plays, shows, and runs the background
transfers the core plans.

## Targets (`project.yml`)

| Target | What |
|---|---|
| `NurVoice` | the app; also the CarPlay scene (`NurVoice/CarPlay/`) |
| `NurVoiceWidgets` | lock and home screen widgets, Control Center toggle and kind control, Live Activity |
| `NurVoiceShare` | share extension: voice messages (.opus), voice memos, audio, video into the App Group inbox |
| `NurVoiceNotify` | notification service: puts the local recording title into Connect's content-free alerts |
| `NurVoiceWatch` | watchOS app: records on the wrist, hands the take to the phone, remote for the phone |

| Path | What |
|---|---|
| `NurVoice/` | `App/`, `Core/` (glue to the Rust core), `Recording/`, `Transfers/`, `Player/`, `Services/`, `Views/`, `System/` (status for widgets and watch, second microphone), `RadioMic/`, `Watch/`, `CarPlay/` |
| `Shared/Group/` | App Group paths and the inbox format (app and extensions) |
| `Shared/Intents/` | App Intents, Live Activity state, controls (app and widgets) |
| `Packages/NurVoiceKit/` | platform-free logic with tests that run on Linux (also linked by the watch app) |
| `NurVoiceCore/` | generated bindings; the XCFramework is built, not checked in |

## Build on a Mac

Needs Xcode 26, [XcodeGen](https://github.com/yonaskolb/XcodeGen)
(`brew install xcodegen`) and Rust via rustup.

```sh
scripts/build-ios-core.sh   # repository root: Rust -> NurVoiceCore/NurVoiceCoreFFI.xcframework + bindings
cd apps/ios
xcodegen generate           # -> NurVoice.xcodeproj (not checked in)
open NurVoice.xcodeproj
```

`build-ios-core.sh` adds the rustup targets `aarch64-apple-ios` and
`aarch64-apple-ios-sim` itself. Rerun it after every change to
`crates/nurvoice-mobile`; it also rewrites the bindings in `NurVoiceCore/`.

### Pictures of the screens

Debug builds show fixed sample data with the launch argument
`-nvSample <scene>` (`NurVoice/Debug/SampleData.swift` lists the scenes).
`scripts/shots.sh OUT_DIR` photographs the devices page, the collection and a
recording that way on an iPhone and an iPad simulator, light and dark; the
pull request check uploads them as `ios-screenshots`.

### Signing

- Set `DEVELOPMENT_TEAM` (project build settings, or `xcodegen` after editing
  `project.yml`). If the bundle ids `org.nurvoice.*` are taken, set
  `NURVOICE_BUNDLE_PREFIX`; ids and the App Group
  (`group.$(NURVOICE_BUNDLE_PREFIX).nurvoice`) follow from it.
- Automatic signing creates the App IDs. In the developer portal the app
  needs the capabilities App Groups (same group on app, widgets, share,
  notify), Push Notifications, App Attest and Data Protection (complete).
- CarPlay: the voice-based-conversation entitlement
  (`com.apple.developer.carplay-voice-based-conversation`) exists from
  iOS 26.4 on and must be requested from Apple. The app's deployment
  target stays iOS 26.0, so on 26.0 to 26.3 there is no CarPlay at all;
  the grid root the scene falls back to below 26.4 is never shown on a
  device. Until the entitlement is granted only simulator builds carry it
  (`NurVoice/NurVoiceSimulator.entitlements`); on devices the CarPlay scene
  stays inert. Once granted, add the key with `true` to the app's
  `entitlements` in `project.yml`. Not checked on a Mac: whether the
  CarPlay Developer Guide's rules for this category (voice template on
  screen whenever the microphone runs, listening on launch) accept a grid
  root with the voice template only while the car records.
- Push through NurVoice Connect needs the gateway to hold the app's APNs key;
  a build with your own team and key uses push stage 2 (key in the node).

## Secrets and backups

The core's directory (Application Support/NurVoice: database with the
pairings, audio, settings) is excluded from backups
(`CoreHost.excludeFromBackup`), and so are the folders of the App Group
container (`Recording/` with the segments of a running recording, `Inbox/`
with shared files, `State/` with the recording titles for notices and the
widget key). A restored or migrated phone is paired anew and gets the
archive back by sync.

These folders have the protection class "until first unlock", not
"complete": background recording and background transfers write there while
the phone is locked. The entitlement's "complete" covers the rest of the
container (caches, temporary files).

Pairing: the QR code from `nurvoicectl pair` carries a one-time code, not a
token. `core.pair(code:lan:)` trades it at the PC (home network from the
Bonjour browse, then the ticket's addresses, then iroh) for this phone's own
token. The code works once and only for a few minutes (10 by default), so
the phone has to reach the PC while pairing; a used or expired code fails
with `MobileError.InvalidInput`.

A code that arrives as a `nurvoice://pair/` link (a web page, another app,
a QR code read by the camera app) opens the same sheet with a warning line
and the addresses and certificate in sight. From a link only a one-time code
is taken: a ticket that carries a ready token (a headless server's
`--ticket`) has to be scanned or typed in the sheet itself
(`PairingCode.carriesToken`). The core refuses a ticket for a PC that is
paired already when its certificate, iroh id or bridge key differ; unpair
first.

The Connect address of a ticket is never stored: it is the one in use while
its PC is the active one and no address is entered in the settings
(`AppSettings.fallbackConnectURL`). A release build takes only `https://`
there.

Requests to a PC are sent only with its pinned certificate: a background
task whose pin is missing is cancelled and planned again, never answered
with CA trust (`PinnedTrust`, `PinBook`). Only requests to Connect (bridge,
push) use the system's trust.

The device tokens (`node-token/<device>`) and the iroh key
(`iroh-secret-key`) live in the keychain: the app opens the core with
`NurVoiceCore.openWithSecrets` and a `KeychainSecretStore` (after first
unlock, this device only, no access group, since no extension needs them).
The database keeps the pairing tickets without their tokens. On the first
start of this version the core moves tokens still in the database and the
old `iroh.key` file into the keychain and deletes them there. While the
keychain cannot be read (before the first unlock) opening fails with
`MobileError.Secrets` if something still has to move, and pairing or
unpairing fail the same way; the next activation tries again.

The push handle from Connect and the APNs token it belongs to are in the
keychain too (`PushSecrets`, same class); an older `settings.json` that
still carries them is rewritten without them.

For recording Live Activities the phone sends the activity token, job IDs,
handle and matching device token to the same gateway over HTTPS
(`POST /connect/v1/push/activity`). Bindings are valid for eight hours from the
first bind, even if the token rotates. Completions stay valid for two
minutes to handle late tokens. Connect prunes expired entries from memory
on the next request and removes them when the handle is deleted. The node's
normal completion alert also triggers a separate ActivityKit end without
an alert. Older gateways, a gateway restart, or a
missing token leave the app's local activity updates in place. The app and
notification extension use the job UUID as the notification identifier
and keep separate local and remote receipts for the last 200 ready jobs
in the App Group without any text. A push after a local fallback replaces
it silently.

Copied transcripts go to the general pasteboard, Universal Clipboard
included, and stay there like any copied text (`Zwischenablage`): copy on
the phone, paste on the Mac. The share extension takes
audio and video files up to 1 GiB and looks at type and size before it
copies. A push without a key the app knows is shown with a fixed neutral
text, never with the text it came with.

## Check on Linux (no Xcode)

```sh
apps/ios/scripts/check-linux.sh
```

1. `swift test` of NurVoiceKit.
2. The generated bindings plus the Foundation-only glue (`CoreHost`,
   `CoreMapping`, `CoreBox`, `ShareInbox`, `InboxEntry`, `SecondMicLinker`)
   are compiled against a host build of `nurvoice-mobile` and run a smoke
   check against the real core.
3. Every other Swift file is parsed (`swiftc -parse`). SwiftUI, UIKit,
   AVFoundation, ActivityKit, CarPlay, WatchConnectivity and friends do not
   exist on Linux, so those files are not type-checked until a Mac builds them.
