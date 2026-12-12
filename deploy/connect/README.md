# NurVoice Connect deployment

Copy `connect.example.toml` to `connect.toml` alongside `docker-compose.yml` and configure the listeners and reverse proxy. For the VPS setup, copy `vps/site.env.example` to `vps/site.env` and set the values for your host. Keep local configuration and APNs keys out of Git.

## App Attest for push registrations

1. Release the iOS app first. It sends a proof with the APNs token, but still works with a gateway in `off` mode.
2. Then update the gateway. Edit the existing section in `connect.toml`. Replace `TEAMID` with the App ID prefix and `org.nurvoice.NurVoice` with the exact, case-sensitive bundle ID of the distributed app. The complete value must match the signed app's `application-identifier` entitlement:

   ```toml
   [attest]
   mode = "log"
   app_ids = ["TEAMID.org.nurvoice.NurVoice"]
   allow_development = false
   ```

3. Check with `nurvoice-connect --config connect.toml --check`, restart the gateway and look for `attested=true` on new registrations from TestFlight or the App Store. Both use [production App Attest](https://developer.apple.com/documentation/devicecheck/preparing-to-use-the-app-attest-service). In `log` mode missing or invalid proofs are logged and accepted. Registrations made while verification was off are not rechecked retroactively.
4. Only after the update has spread and you have confirmed valid proofs, change `mode` to `"require"`, check and restart again. Missing or invalid proofs now get HTTP 403, including on unsupported devices and during Apple outages. Return to `"log"` if needed. This setting does not protect mailbox writes, wake requests or unregister requests.

## Bridge rollout

1. Update the iOS app and `nurvoiced` (and any `nurvoice-server` worker using the bridge) before updating the gateway. The updated clients still work with the old gateway.
2. Update the gateway. Keep its bridge data directory, including `gateway.key`, across restarts. By default, listing, reading and deleting now require the mailbox owner's proof. Uploads remain compatible with older clients.
3. If any older clients still need access, temporarily set `open_mailboxes = true` in the gateway's `[bridge]` section. This allows unauthenticated listing, reading and deletion of encrypted objects, not their replacement. Set it back to `false` as soon as the remaining clients have been updated.
