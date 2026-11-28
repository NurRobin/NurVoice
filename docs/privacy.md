# Privacy

*Last updated: 28 November 2026 · [Deutsch](privacy.de.md)*

NurVoice records speech and turns it into text on computers you own. There is no NurVoice account, no analytics, no advertising and no tracking. This page says what data exists, where it goes and who can see it. It covers the desktop apps, the headless server and the iPhone app (with its Watch app, widgets and extensions).

Responsible for this app: Deadweightlabs UG (haftungsbeschränkt), Robin Gramb, robin@nurrobin.de. Deadweightlabs publishes the iPhone app in the App Store.

## On your devices

Recordings, transcripts, titles, summaries and settings are stored on your own devices: the computer running NurVoice and, if you use it, your iPhone. They are not sent to the developer. The iPhone app keeps its data inside the app and excludes it from iCloud and device backups. Deleting the app deletes that data.

## Between your devices

The iPhone app sends recordings only to computers you paired yourself, by scanning a QR code or entering a pairing code. The connection is encrypted end to end, with the computer's certificate pinned at pairing. The computer transcribes the recording and sends the text back. Your devices may also keep their archives in sync with each other the same way.

## NurVoice Connect

To reach your computer while you are away from home and to wake the app when a transcript is ready, the iPhone app uses NurVoice Connect, a server run by the developer at connect.nurvoice.nurrobin.de. You can run your own Connect server instead. Connect has three parts:

- **Notifications.** The app registers its Apple push token with Connect and gets a random handle back, which it gives to your paired computers. When a transcript is ready, your computer asks Connect to send a notification by that handle. The notification contains no transcript text; the app fills in the recording's title on your phone. Connect stores the push token and a hash of the handle until the app removes its registration.
- **Relay.** If your phone and computer cannot connect directly, encrypted traffic between them passes through the relay. The relay cannot read it. It sees IP addresses, amounts of data and timing while the connection is open and stores none of it.
- **Mailbox.** In the background, iOS only lets apps upload over plain HTTPS. The app then encrypts the recording for your computer and leaves it in a mailbox on Connect; your computer collects it and leaves the encrypted result for the phone. Connect cannot decrypt either. Objects are deleted after 72 hours at the latest, or sooner once they have been collected.

Connect's logs record errors, not IP addresses or contents. The server is hosted in Germany.

Legal basis: providing the service you asked for (GDPR Art. 6(1)(b)).

## Optional services you choose

- **AI titles and summaries** (desktop, off by default): transcripts go to the AI provider you configure, under that provider's terms.
- **Speech models** (desktop): downloaded from Hugging Face, which sees your IP address.
- **Update check** (desktop, opt-in): asks GitHub for the latest release, which sees your IP address.
- **Apple**: push notifications are delivered by Apple's push service. Crash and usage data reach the developer only if you have agreed to share them with app developers in iOS settings.

## Other people's voices

Recording someone may require their consent, depending on where you are. You are responsible for that.

## Demo server for App Review

For Apple's app review the developer runs a separate demo computer. Only devices paired with its review code use it. It transcribes the recordings it receives and keeps no copy afterwards.

## Your rights

You can ask for access to, correction or deletion of personal data the developer holds about you, and complain to a data protection authority. Since almost everything stays on your own devices, the developer usually holds nothing except a push registration. It is removed when the app unregisters, or when Apple reports the push token as no longer valid after the app is deleted. Write to robin@nurrobin.de.

## Changes

Changes to this page are visible in the history of this file in the [NurVoice repository](https://github.com/NurRobin/NurVoice/commits/main/docs/privacy.md).
