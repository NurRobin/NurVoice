# Review worker with testers

`compose.yaml` runs a NurVoice worker that a paired iPhone reaches without an open port: iroh through the Connect relay, and the Connect bridge for background uploads. It was set up for Apple's app review, with one client in `server.toml`. The same worker can serve friends and family who try the app from TestFlight and run no NurVoice on a PC. Each of them gets a token of their own and can be revoked alone.

Setup of the worker is in the header of `compose.yaml`. The commands below need an image built from a revision that has `nurvoice-server tester`; after updating the image run `docker compose up -d` once.

## Add a tester

```sh
./tester.sh add alex                 # writes ./alex.png
./tester.sh add alex /path/alex.png
```

The name is yours to pick (`a-z`, `0-9`, `-`, `_`). It shows up in the server's log, so use a nickname if that matters.

The command prints the pairing ticket as a link (`NURVOICE://PAIR/...`) and as a code (`NV1...`) and writes it as a QR picture. The ticket holds the token and is shown this once. The server keeps only the SHA-256 of the token, in `testers.toml` in its data volume; `server.toml` is not touched. The running server knows the tester from its next request on, without a restart.

The ticket reaches your terminal through the output of a one-off container. The script runs that container without a log driver (`tester.compose.yaml`): journald or syslog, the default of Podman and of many Docker hosts, would otherwise keep the token in the host's log. If you run the command by hand with `docker compose run`, lay that file over `compose.yaml` the same way.

With `sudo docker compose` or Podman set `COMPOSE`, for example `COMPOSE="sudo docker compose" ./tester.sh add alex`; for `podman-compose` also `ENGINE=podman`.

## Hand over the ticket

1. Invite the person to the TestFlight build.
2. Give them the ticket over a channel you trust, to them alone: the QR picture if they can scan it with the iPhone (your screen, a second device, a print), otherwise the code as text. Whoever has it can use the worker until you revoke it.
3. In the app they open the pairing screen and scan the QR code, or tap "enter code" and paste the code. The app shows the node's name (`name` in `server.toml`) and "no certificate · iroh"; they confirm with "pair".
4. Delete the picture and the message afterwards. One ticket per person and device.

The link is what the QR code holds. Opened as a link on the iPhone it does not pair: the app refuses a link from outside that carries a ready token.

## What testers are told

Tell them before they pair, in your own words:

- The node belongs to you. Recordings they send for transcription go to your machine and are turned into text there.
- Nothing of it is kept on the node. The audio is in memory while the job runs. The text stays until the app fetched it, at most `keep_finished_secs` (15 minutes by default). Recordings and transcripts live on their phone.
- You can see that they used the node, when, and how many minutes a day, under the name you gave them. Not what they said.
- The limits below, and that you can end their access at any time.
- It is a test setup: when the machine is off, nothing is transcribed.

## Revoke a tester

```sh
./tester.sh revoke alex
./tester.sh list
```

This removes that one tester; the other testers and the clients of `server.toml` are not touched. The token stops working with the next request. The script also sends the server SIGHUP, which ends the tester's jobs at once and forgets its results, push targets and the day's count. Whenever it cannot send the signal (no running server, a container older than the image, an engine it cannot ask), it says so; the tester is out all the same, only a job of theirs that runs at that moment still runs to its end.

The same name added again is a new client with a new token and inherits nothing.

## Limits

All testers share the limits of `[testers]` in `server.toml` (see `server.example.toml`); a change needs a restart. Without the section the defaults hold.

| Setting | Default | Beyond it |
| --- | --- | --- |
| `max_active_jobs` | 2 | `503 busy`: the app shows "PC busy" and sends again by itself; a bridge upload waits. |
| `max_upload_mb` | 50 | `413 payload_too_large`: the app marks the recording as failed and shows the limit. |
| `max_audio_minutes_per_day` | 60 | The job ends as failed with `rate_limited` and a message. From 00:00 UTC "Try again" works when the app reaches the node directly (app open); see below for the bridge. |
| `keep_finished_secs` | 900 | Not a limit: a tester's result is forgotten this long after its job ended. |

A job counts toward the day once its audio is decoded, however it ends; a job cancelled before it started does not. A recording longer than what is left of the day is refused, is decoded no further than that rest, and the attempt counts as one minute. A tester's job never runs as urgent, whatever the app asks for.

Over the bridge the node remembers the id of a job that ended as done for 30 days (`bridge.done`), so an upload that comes back does not run twice. A job that failed is not remembered: it runs again when it is sent again, also on the next day. The app takes a new job id for a retry that travels over the bridge, because the failed job's result object stays in its mailbox (written once); an older app that keeps the id gets a node that runs the job, but still reads the old failure. The clients of `[[tokens]]` are not held to these; they can get limits of their own, see `deploy/server/server.example.toml`. `[worker] max_queued` is the waiting room for everybody together.

## What the node keeps

In memory: the audio of a job until it ends, and a tester's result for `keep_finished_secs` after that, at most the last 16 per tester. An Ogg/Opus upload is decoded straight from memory; no temporary file is made.

In the data volume, besides the node's keys:

| File | Content |
| --- | --- |
| `testers.toml` | Name, token hash and time added per tester; revoked client ids for 30 days. |
| `usage.json` | Milliseconds of audio per client for the current day; with `[cloud]` also per month and the free sample (rows ending in `/month` and `/total`). |
| `push.json` | The push targets the paired apps registered. |
| `bridge.done` | Job ids that ended as done and went out over the bridge, for 30 days, so an upload does not run twice. |

The log names jobs and clients by id, the stations of a job with their times, and errors. It holds no transcript text; `crates/nurvoice-server/tests/testers.rs` checks that for the server at the most talkative log level. From the audio itself the engine process logs one thing at the default level, and only with ONNX models: into how many pieces a long recording was cut and how many held speech. Leave `RUST_LOG` unset; raising it lets whisper.cpp add lines of its own, such as the detected language.

A result that goes back over the bridge is put into the app's mailbox at the Connect server, encrypted for that app. How long it stays there is the gateway's matter.

A `usage.json` that cannot be read is moved aside as `usage.json.broken-<unix time>`. With `[cloud]` the server then refuses to start (an empty ledger would give every client, the used-up free samples included, a new allowance); put a backup back or start again to begin with an empty ledger. Without `[cloud]` it starts empty.

Rolling back to a build from before the periods existed: that build reads only day rows, so it drops the `/month` and `/total` rows with the first write. The free samples are then unused again for everybody. Keep a copy of `usage.json` before a rollback and put it back when the new build returns.

## Without Docker

The script wraps the server's own command:

```sh
nurvoice-server --config server.toml tester add alex --qr alex.png
nurvoice-server --config server.toml tester revoke alex
nurvoice-server --config server.toml tester list
```

Run it as the user the server runs as: while the server cannot read `testers.toml` (written by another user, or broken by hand), no tester gets in. `systemctl reload nurvoice-server` (SIGHUP) makes a running server look at the table at once. Testers need a server whose one role is worker. A tester is a foreign client: it transcribes and gets pushes, but cannot sync, add to recordings or archive, and its jobs run in the lowest class under its client id. A router would hand its jobs to other nodes without these limits.

## Device list: who belongs to it

Two PCs that are paired with each other over the LAN or a URL only (TCP) do not end up on each other's device list. Only a transport that proves the peer's key (iroh) lets a PC take the other's entry, and even then the entry is known but not listed until a member countersigns it (a scan, a pairing, or the peer coming in with its own token). Until then no code is redeemed for it and no job goes there; its entries from `meet` are still synced (`peer_syncs`) but are given no jobs. To bring two PCs onto one list, pair them over iroh, or scan one with the other's phone.

A removed device stays removed. Nothing lifts a removal, not even the device itself; to use it again, give it a new device id and take it in by a scan or a pairing.

## Rolling back to an older build

A build with the device list (archive schema 12 to 14: device list, shares, pairing kinds) migrates the archive on its first start. From this build on, a build that is older than the archive's schema refuses to start (`this archive was written by a newer NurVoice`) instead of running on rows it does not understand. Builds from before this check do not have it and cannot be changed afterwards: they start on a migrated archive without a word. Before you start one of those on it:

1. Stop the new build. Keep a copy of `nurvoice.db` and the node directory.
2. Remove the shadow ops: operations under the device's local shadow origin belong to recordings marked local, which the older build does not know to keep back and would offer to a peer. Either delete those ops from the sync log or do not roll back a device that holds local recordings.
3. Check the marks and roles: recordings with `share` or `exposed = 0` in `recordings`, and the `role` of every device in `device_list` (an older build ignores `compute_only` and would send archive data to such a device). Set them right by hand first.
4. Tokens that were bound to a device stay valid for the older build, which does not look at the list: remove the ones of devices you removed (`nurvoicectl unpair`).

To go forward again, start the new build; it takes the archive as it is.
