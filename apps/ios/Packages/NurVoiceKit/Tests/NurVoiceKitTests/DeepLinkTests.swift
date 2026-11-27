import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct DeepLinkTests {
    private func link(_ s: String) -> DeepLink? { DeepLink(url: URL(string: s)!) }

    @Test func parsesTheAppLinks() {
        #expect(link("nurvoice://record?kind=meeting&key=k1") == .record(kind: .meeting, key: "k1"))
        #expect(link("nurvoice://record") == .record(kind: .memo, key: nil))
        #expect(link("NurVoice://PAIR/NV1ABC") == .pair(code: "NurVoice://PAIR/NV1ABC"))
        #expect(link("nurvoice://queue") == .queue)
        #expect(link("nurvoice://radiomic") == .radioMic)
        #expect(link("nurvoice://other") == nil)
        #expect(link("https://queue") == nil)
    }

    /// A pairing link (or any other view) opened while the app is locked
    /// must not show above the lock cover: it waits for the unlock.
    @Test func linksWaitForTheUnlock() {
        var gate = DeferredLinks()
        let pair = DeepLink.pair(code: "nurvoice://pair/NV1A")
        #expect(gate.admit(pair, locked: true) == nil)
        #expect(gate.admit(.radioMic, locked: true) == nil)
        #expect(gate.admit(.queue, locked: true) == nil)
        // a newer pairing link replaces the older one
        let newer = DeepLink.pair(code: "nurvoice://pair/NV1B")
        #expect(gate.admit(newer, locked: true) == nil)
        #expect(gate.pending == [.radioMic, .queue, newer])
        #expect(gate.release() == [.radioMic, .queue, newer])
        #expect(gate.pending.isEmpty)
        #expect(gate.release().isEmpty)
    }

    @Test func unlockedLinksRunAtOnce() {
        var gate = DeferredLinks()
        #expect(gate.admit(.queue, locked: false) == .queue)
        #expect(gate.pending.isEmpty)
    }

    /// The widget's record link starts the microphone even while locked:
    /// recording shows nothing of the archive.
    @Test func recordRunsWhileLocked() {
        var gate = DeferredLinks()
        let rec = DeepLink.record(kind: .memo, key: "k")
        #expect(gate.admit(rec, locked: true) == rec)
        #expect(gate.pending.isEmpty)
    }
}

/// The one question the app asks of a ticket itself: does it carry a ready
/// device token? (`crates/nurvoice-proto/src/pairing.rs` is the format.)
@Suite struct PairingCodeTests {
    /// A ticket as the node encodes it: fields `tag, LEB128 length, bytes`,
    /// four checksum bytes (not looked at here), base32 without padding.
    private func ticket(_ fields: [(UInt8, [UInt8])]) -> String {
        var b: [UInt8] = []
        for (tag, v) in fields {
            b.append(tag)
            var n = v.count
            repeat {
                let byte = UInt8(n & 0x7f)
                n >>= 7
                b.append(n == 0 ? byte : byte | 0x80)
            } while n != 0
            b += v
        }
        b += [0, 0, 0, 0]
        let alphabet = Array("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567")
        var out = "NV1"
        var acc: UInt32 = 0
        var bits = 0
        for byte in b {
            acc = (acc << 8 | UInt32(byte)) & 0xffff
            bits += 8
            while bits >= 5 {
                bits -= 5
                out.append(alphabet[Int(acc >> UInt32(bits)) & 31])
            }
        }
        if bits > 0 { out.append(alphabet[Int(acc << UInt32(5 - bits)) & 31]) }
        return out
    }

    private let device = (UInt8(1), [UInt8](repeating: 7, count: 16))
    private let name = (UInt8(2), Array("werkstatt-pc".utf8))
    private let address = (UInt8(3), Array("https://192.0.2.7:7473".utf8))
    private let pin = (UInt8(5), [UInt8](repeating: 9, count: 32))

    @Test func aOneTimeCodeIsNoToken() {
        // as `nurvoicectl pair` writes it: tag 4 present but empty, the code in tag 10
        let t = ticket([device, name, address, (4, []), pin, (10, Array("einmal-code".utf8))])
        #expect(PairingCode.looksLikeTicket(t))
        #expect(!PairingCode.carriesToken(t))
        #expect(!PairingCode.carriesToken("nurvoice://pair/" + t.lowercased()))
    }

    @Test func aReadyTokenIsFound() {
        let t = ticket([device, name, address, (4, Array("made-up-token".utf8)), pin])
        #expect(PairingCode.carriesToken(t))
        #expect(PairingCode.carriesToken("NURVOICE://PAIR/" + t))
        // spaces and dashes as a typed code has them
        #expect(PairingCode.carriesToken(String(t.prefix(10)) + " - " + String(t.dropFirst(10))))
        // a long field before it (two length bytes) and an empty token first
        let long = ticket([device, (3, [UInt8](repeating: 0x61, count: 300)), (4, []), (4, [0x78])])
        #expect(PairingCode.carriesToken(long))
    }

    @Test func brokenInputIsNoToken() {
        #expect(!PairingCode.carriesToken(""))
        #expect(!PairingCode.carriesToken("NV1"))
        #expect(!PairingCode.carriesToken("NV1ABC"))
        #expect(!PairingCode.carriesToken("NV1!!!!"))
        // a length that runs past the end
        #expect(!PairingCode.carriesToken(ticket([(2, [1, 2, 3])]).replacingOccurrences(of: "NV1", with: "NV1AK7Q")))
    }
}

@Suite struct ConnectAddressTests {
    @Test func plainHTTPOnlyWhereAllowed() {
        #expect(AppSettings.normalizedURL("https://connect.example/", allowPlainHTTP: false) == "https://connect.example")
        #expect(AppSettings.normalizedURL("http://connect.example", allowPlainHTTP: false) == nil)
        #expect(AppSettings.normalizedURL("http://127.0.0.1:8080", allowPlainHTTP: true) == "http://127.0.0.1:8080")
        #expect(AppSettings.normalizedURL("ftp://connect.example", allowPlainHTTP: true) == nil)
    }

    /// The handle that wakes the phone is not written into the settings file.
    @Test func thePushHandleStaysOutOfTheFile() throws {
        var s = AppSettings()
        s.pushHandle = "handle"
        s.pushToken = "token"
        let json = String(decoding: try JSONEncoder().encode(s), as: UTF8.self)
        #expect(!json.contains("handle") && !json.contains("token"))
        // an older file that still has them is read
        let old = Data(#"{"pushHandle":"h","pushToken":"t","bridge":false}"#.utf8)
        let read = try JSONDecoder().decode(AppSettings.self, from: old)
        #expect(read.pushHandle == "h" && read.pushToken == "t" && !read.bridgeEnabled)
    }
}
