# NurVoice Connect deployment

Copy `connect.example.toml` to `connect.toml` alongside `docker-compose.yml` and configure the listeners and reverse proxy. For the VPS setup, copy `vps/site.env.example` to `vps/site.env` and set the values for your host. Keep local configuration and APNs keys out of Git.

On the VPS, `install.sh` builds `connect.toml` from the repository on every deploy, so a hand-edited `[gate]` (or `[attest]`) on the host is gone after the next one. Set the gate in `site.env` instead: `NVC_GATE=1` (needs `NVC_ATTEST_APP_ID`, the app the gate serves) and, optionally, `NVC_GATE_PROCESSOR`, `NVC_GATE_CLOUD_MAILBOX`, `NVC_GATE_SANDBOX_CLASS` and `NVC_GATE_PRODUCTION_CLASS` (`beta`, `review` or `trial`). Without `NVC_GATE=1` no `[gate]` is written; taking it out again is needed before rolling back to a binary without the gate. The signing key and HMAC secret stay in the data directory across deploys. See `vps/site.env.example`.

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

## Recording Live Activities

`POST /connect/v1/push/activity` checks the device handle against the registered device token. It cannot prove the ActivityKit token belongs to that device. App Attest covers registration, not this binding, and `log` accepts registrations without proof. Treat activity tokens as secrets: someone who learns one could end that activity early. Connect allows one end attempt per token across all handles in eight hours, including direct Live Activity wakes. The limit uses a token digest in memory and resets on restart.

A binding covers up to 32 jobs and expires eight hours after the first bind. Token rotation does not extend it. Connect retains the terminal state for up to two minutes so a replacement token can still receive the end. Each completion can target at most three distinct tokens, including the original. Deleting the handle clears its binding and completions; any request prunes expired entries. When all `limits.max_tracked` slots are occupied, new bindings receive HTTP 503 with `Retry-After`. Device alerts still work.

## Bridge rollout

1. Update the iOS app and `nurvoiced` (and any `nurvoice-server` worker using the bridge) before updating the gateway. The updated clients still work with the old gateway.
2. Update the gateway. Keep its bridge data directory, including `gateway.key`, across restarts. By default, listing, reading and deleting now require the mailbox owner's proof. Uploads remain compatible with older clients.
3. If any older clients still need access, temporarily set `open_mailboxes = true` in the gateway's `[bridge]` section. This allows unauthenticated listing, reading and deletion of encrypted objects, not their replacement. Set it back to `false` as soon as the remaining clients have been updated.
