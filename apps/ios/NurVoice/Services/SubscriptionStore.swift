import Foundation
import NurVoiceKit
import StoreKit

/// The cloud subscription in StoreKit 2: loads the products named in the
/// build (`NVSubscriptionProducts` in Info.plist, comma-separated; none
/// means the build sells nothing), buys, watches `Transaction.updates` and
/// hands the held transactions to the grant request. The gate, not this
/// class, decides what a transaction is worth: this only forwards them.
///
/// Family Sharing is an App Store Connect setting (off for the product);
/// nothing here reads `ownershipType` or accepts a shared purchase on its own.
@MainActor
@Observable
final class SubscriptionStore {
    enum Outcome {
        case purchased
        /// Ask to Buy or a payment that is not through yet; `Transaction.updates` delivers it.
        case pending
        case cancelled
        case failed(String)
    }

    /// The product ids this build sells.
    nonisolated static var productIDs: [String] {
        SubscriptionProducts.ids(Bundle.main.object(forInfoDictionaryKey: "NVSubscriptionProducts") as? String)
    }

    /// Terms of the loaded products, in the order of the ids.
    private(set) var terms: [SubscriptionTerms] = []
    /// A subscription of this build is active (`currentEntitlements`).
    private(set) var entitled = false
    private(set) var buying = false

    private var products: [String: Product] = [:]
    private var updates: Task<Void, Never>?

    /// Called when the store reports a transaction (a purchase on another
    /// device, a renewal, a refund): the app asks for a new approval.
    var onChange: (@MainActor () async -> Void)?

    var offered: Bool { !Self.productIDs.isEmpty }

    #if DEBUG
    /// Terms for the screenshot scenes; the store is not asked.
    func showSample(_ terms: [SubscriptionTerms], entitled: Bool) {
        self.terms = terms
        self.entitled = entitled
    }
    #endif

    /// Starts watching `Transaction.updates` once. Event driven: nothing
    /// runs while the store is quiet.
    func observe() {
        guard offered, updates == nil else { return }
        updates = Task { [weak self] in
            for await result in Transaction.updates {
                if case .verified(let t) = result { await t.finish() }
                await self?.refreshEntitlement()
                await self?.onChange?()
            }
        }
    }

    /// Loads the products and the entitlement. Quiet on a failure: the
    /// app shows no purchase until it worked.
    func load() async {
        guard offered else { return }
        await refreshEntitlement()
        guard let loaded = try? await Product.products(for: Self.productIDs) else { return }
        products = Dictionary(uniqueKeysWithValues: loaded.map { ($0.id, $0) })
        var out: [SubscriptionTerms] = []
        for id in Self.productIDs {
            guard let p = products[id], let sub = p.subscription else { continue }
            var free: (Int, SubscriptionTerms.Unit)?
            if let offer = sub.introductoryOffer, offer.paymentMode == .freeTrial,
               await sub.isEligibleForIntroOffer {
                free = (offer.period.value, Self.unit(offer.period.unit))
            }
            out.append(SubscriptionTerms(productID: id, price: p.displayPrice, unit: Self.unit(sub.subscriptionPeriod.unit),
                                         unitCount: sub.subscriptionPeriod.value, freeIntro: free))
        }
        terms = out
    }

    private static func unit(_ u: Product.SubscriptionPeriod.Unit) -> SubscriptionTerms.Unit {
        switch u {
        case .day: .day
        case .week: .week
        case .month: .month
        case .year: .year
        @unknown default: .month
        }
    }

    /// Whether this copy of the app came from TestFlight (or Xcode) and not
    /// from the App Store; `nil` when the store does not answer.
    nonisolated static func fromTestFlight() async -> Bool? {
        switch try? await AppTransaction.shared {
        case .verified(let t), .unverified(let t, _): t.environment != .production
        case nil: nil
        }
    }

    func refreshEntitlement() async {
        entitled = !(await Self.heldTransactions()).isEmpty
    }

    func purchase(_ productID: String) async -> Outcome {
        guard let product = products[productID] else { return .failed(tr("The subscription is not available.")) }
        buying = true
        defer { buying = false }
        do {
            switch try await product.purchase() {
            case .success(let result):
                switch result {
                case .verified(let t):
                    await t.finish()
                    await refreshEntitlement()
                    return .purchased
                case .unverified:
                    return .failed(tr("The purchase could not be verified."))
                }
            case .pending: return .pending
            case .userCancelled: return .cancelled
            @unknown default: return .cancelled
            }
        } catch {
            return .failed(error.localizedDescription)
        }
    }

    /// The `jwsRepresentation` of every subscription of this build the
    /// store holds for the person (`Transaction.currentEntitlements`), at
    /// most as many as the gate reads. Verified or not: the gate checks
    /// Apple's signature itself.
    nonisolated static func heldTransactions() async -> [String] {
        let ids = productIDs
        guard !ids.isEmpty else { return [] }
        var held: [(jws: String, productID: String, purchased: Date)] = []
        for await result in Transaction.currentEntitlements {
            let t: Transaction
            switch result {
            case .verified(let v): t = v
            case .unverified(let v, _): t = v
            }
            held.append((result.jwsRepresentation, t.productID, t.purchaseDate))
        }
        return SubscriptionProducts.pick(held, products: ids)
    }
}
