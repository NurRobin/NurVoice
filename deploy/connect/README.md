# NurVoice Connect deployment

Copy `connect.example.toml` to `connect.toml` alongside `docker-compose.yml` and configure the listeners and reverse proxy. For the VPS setup, copy `vps/site.env.example` to `vps/site.env` and set the values for your host. Keep local configuration and APNs keys out of Git.

## App Attest for push registrations

1. Release the iOS app first. It sends a proof with the APNs token, but still works with a gateway in `off` mode.
2. Then update the gateway. Edit the existing section in `connect.toml`. Replace `TEAMID` with the App ID prefix and `bundle.id` with the exact, case-sensitive bundle ID of the distributed app. The complete value must match the signed app's `application-identifier` entitlement:

   ```toml
   [attest]
   mode = "log"
   app_ids = ["TEAMID.bundle.id"]
   allow_development = false
   ```

3. Check with `nurvoice-connect --config connect.toml --check`, restart the gateway and look for `attested=true` on new registrations from TestFlight or the App Store. Both use [production App Attest](https://developer.apple.com/documentation/devicecheck/preparing-to-use-the-app-attest-service). In `log` mode missing or invalid proofs are logged and accepted. Registrations made while verification was off are not rechecked retroactively.
4. **Keep `mode = "log"` as long as you support older app versions or devices without App Attest.** With `require`, older versions lose push when their APNs token rotates. Unsupported devices cannot register at all, even after an app update.
5. Only after ending support for those clients and confirming valid proofs, set `mode = "require"`, check and restart again. Missing or invalid proofs get HTTP 403, including during Apple outages. Return to `"log"` if needed. This setting does not protect mailbox writes, wake requests or unregister requests.

Older apps stored handles without the issuing gateway. Keep the gateway database across the update and forward the `Authorization` header on `DELETE /connect/v1/push/register` unchanged. The updated gateway also accepts `LegacyPushV1` for these encrypted deletions, even in `off` mode. Until the issuer confirms deletion, the app keeps the pending handle in the keychain. It retries on activation after one day, then doubles the interval up to 30 days. A 404 can also mean that an attested registration already replaced the handle. If the original gateway is no longer among the app's known addresses, it cannot complete cleanup.

## Bridge rollout

1. Update the iOS app and `nurvoiced` (and any `nurvoice-server` worker using the bridge) before updating the gateway. The updated clients still work with the old gateway.
2. Update the gateway. Keep its bridge data directory, including `gateway.key`, across restarts. By default, listing, reading and deleting now require the mailbox owner's proof. Uploads remain compatible with older clients.
3. If any older clients still need access, temporarily set `open_mailboxes = true` in the gateway's `[bridge]` section. This allows unauthenticated listing, reading and deletion of encrypted objects, not their replacement. Set it back to `false` as soon as the remaining clients have been updated.
