# NurVoice Connect deployment

Copy `connect.example.toml` to `connect.toml` alongside `docker-compose.yml` and configure the listeners and reverse proxy. For the VPS setup, copy `vps/site.env.example` to `vps/site.env` and set the values for your host. Keep local configuration and APNs keys out of Git.

## Bridge rollout

1. Update the iOS app and `nurvoiced` (and any `nurvoice-server` worker using the bridge) before updating the gateway. The updated clients still work with the old gateway.
2. Update the gateway. Keep its bridge data directory, including `gateway.key`, across restarts. By default, listing, reading and deleting now require the mailbox owner's proof. Uploads remain compatible with older clients.
3. If any older clients still need access, temporarily set `open_mailboxes = true` in the gateway's `[bridge]` section. This allows unauthenticated listing, reading and deletion of encrypted objects, not their replacement. Set it back to `false` as soon as the remaining clients have been updated.
