import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct PurchaseTests {
    @Test func productIdsComeFromOneCommaSeparatedValueAndEmptyMeansNoPurchase() {
        #expect(SubscriptionProducts.ids(nil).isEmpty)
        #expect(SubscriptionProducts.ids("").isEmpty)
        #expect(SubscriptionProducts.ids(" , ,").isEmpty)
        #expect(SubscriptionProducts.ids("a.b, c.d ,a.b") == ["a.b", "c.d"])
    }

    @Test func onlyTheBuildsSubscriptionsGoToTheGateNewestFirstAndNotMoreThanItReads() {
        let t0 = Date(timeIntervalSince1970: 1_000)
        let held: [(jws: String, productID: String, purchased: Date)] = [
            ("old", "p", t0), ("other", "x", t0 + 5), ("new", "p", t0 + 9),
            ("c", "q", t0 + 1), ("d", "q", t0 + 2), ("e", "q", t0 + 3),
        ]
        let picked = SubscriptionProducts.pick(held, products: ["p", "q"])
        #expect(picked == ["new", "e", "d", "c"])
        #expect(picked.count <= SubscriptionProducts.maxTransactions)
        #expect(!picked.contains("other"))
        #expect(SubscriptionProducts.pick(held, products: []).isEmpty)
    }

    @Test func theReasonTheCloudGaveDecidesTheWaitingWord() {
        let far = UInt64(Date().addingTimeInterval(86_400).timeIntervalSince1970 * 1000)
        // a used-up sample is no "runs tomorrow", however far its next try is
        #expect(CloudWords.waitBlock(.trialUsed, detail: nil, retryAtMs: far) == .cloudWaiting)
        #expect(CloudWords.waitBlock(.monthlyLimit, detail: nil, retryAtMs: far) == .cloudWaiting)
        #expect(CloudWords.waitBlock(.processorBusy, detail: "today", retryAtMs: far) == .cloudWaiting)
        #expect(CloudWords.waitBlock(.dailyLimit, detail: nil, retryAtMs: nil) == .cloudDailyLimit)
        #expect(CloudWords.waitBlock(.budget, detail: nil, retryAtMs: nil) == .cloudDailyLimit)
        // no reason: the old guess
        #expect(CloudWords.waitBlock(nil, detail: nil, retryAtMs: far) == .cloudDailyLimit)
        #expect(CloudWords.waitBlock(nil, detail: nil, retryAtMs: nil) == .cloudWaiting)
    }

    @Test func aPurchaseIsOfferedForTheSampleAndTheMonthOnlyWhereThereIsSomethingToBuy() {
        #expect(CloudWords.offersPurchase(.trialUsed, canBuy: true))
        #expect(CloudWords.offersPurchase(.monthlyLimit, canBuy: true))
        #expect(!CloudWords.offersPurchase(.trialUsed, canBuy: false))
        for r in [WaitKey.dailyLimit, .budget, .processorBusy] { #expect(!CloudWords.offersPurchase(r, canBuy: true)) }
        #expect(!CloudWords.offersPurchase(nil, canBuy: true))
    }

    @Test func aHeldSubscriptionAsksForANewApprovalUntilItShowsAsOne() {
        #expect(CloudWords.wantsUpgrade(entitled: true, grantClass: "trial"))
        #expect(CloudWords.wantsUpgrade(entitled: true, grantClass: "beta"))
        #expect(!CloudWords.wantsUpgrade(entitled: true, grantClass: "subscription"))
        #expect(!CloudWords.wantsUpgrade(entitled: false, grantClass: "trial"))
        // no approval at all is the ordinary request, not an upgrade
        #expect(!CloudWords.wantsUpgrade(entitled: true, grantClass: nil))
    }

    @Test func theStoresTermsAreTheTextOfThePriceAndOfTheFreeStart() {
        let t = SubscriptionTerms(productID: "p", price: "4,99 €", unit: .month, freeIntro: (1, .month))
        #expect(t.priceText == "4,99 € / month")
        #expect(t.introText == "first month free")
        #expect(SubscriptionTerms(productID: "p", price: "9", unit: .year).introText == nil)
        #expect(SubscriptionTerms(productID: "p", price: "9", unit: .month, unitCount: 3).priceText == "9 / 3 months")
        #expect(SubscriptionTerms(productID: "p", price: "1", unit: .week, freeIntro: (2, .week)).introText == "first 2 weeks free")
        #expect(t == SubscriptionTerms(productID: "p", price: "4,99 €", unit: .month, freeIntro: (1, .month)))
        #expect(t != SubscriptionTerms(productID: "p", price: "4,99 €", unit: .month))
    }

    @Test func aNewProcessorIsAskedForAndTheCloudRowSaysSo() {
        let line = CloudLine(state: .needsConsent(processor: "groq"), enabled: true, attestSupported: true)
        #expect(line.kind == .needsConsent)
        #expect(line.word() == "needs consent")
        #expect(!line.canBuy)
        #expect(!CloudStateKey.needsConsent(processor: "groq").wantsGrant)
        #expect(BlockKey.cloudNeedsConsent.fix == .cloudConsent)
        #expect(CloudProcessor.name("groq") == "Groq (USA)")
        #expect(CloudProcessor.name("mistral") == "mistral")
    }

    @Test func theCloudRowOffersAPurchaseOnlyWhileTheCloudWorks() {
        let valid = CloudLine(state: .valid(expiresAt: Int64(Date().timeIntervalSince1970) + 86_400 * 20), enabled: true,
                              attestSupported: true)
        #expect(valid.canBuy)
        for state in [CloudStateKey.off, .noGrant, .notConfigured, .refused(.blocked, retryAtMs: UInt64.max)] {
            #expect(!CloudLine(state: state, enabled: true, attestSupported: true).canBuy)
        }
    }
}
