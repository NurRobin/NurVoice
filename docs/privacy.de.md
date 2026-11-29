# Datenschutz

*Stand: 28. November 2026 · [English](privacy.md)*

NurVoice nimmt Sprache auf und macht daraus Text, auf Computern, die dir gehören. Es gibt kein NurVoice-Konto, keine Analyse, keine Werbung und kein Tracking. Hier steht, welche Daten es gibt, wohin sie gehen und wer sie sehen kann. Das gilt für die Desktop-Apps, den Server ohne Oberfläche und die iPhone-App (mit Watch-App, Widgets und Erweiterungen).

Verantwortlich für diese App: Deadweightlabs UG (haftungsbeschränkt), Robin Gramb, robin@nurrobin.de. Deadweightlabs veröffentlicht die iPhone-App im App Store.

## Auf deinen Geräten

Aufnahmen, Transkripte, Titel, Zusammenfassungen und Einstellungen liegen auf deinen eigenen Geräten: dem Computer, auf dem NurVoice läuft, und, wenn du sie nutzt, deinem iPhone. Sie gehen nicht an den Entwickler. Die iPhone-App hält ihre Daten in der App und nimmt sie aus iCloud- und Geräte-Backups heraus. Wer die App löscht, löscht diese Daten.

## Zwischen deinen Geräten

Die iPhone-App schickt Aufnahmen nur an Computer, die du selbst gekoppelt hast, per QR-Code oder Kopplungscode. Die Verbindung ist Ende-zu-Ende-verschlüsselt, das Zertifikat des Computers wird beim Koppeln festgehalten. Der Computer transkribiert die Aufnahme und schickt den Text zurück. Auf demselben Weg können deine Geräte ihr Archiv untereinander abgleichen.

## NurVoice Connect

Um deinen Computer auch unterwegs zu erreichen und die App zu wecken, wenn ein Transkript fertig ist, nutzt die iPhone-App NurVoice Connect, einen Server des Entwicklers unter connect.nurvoice.nurrobin.de. Du kannst stattdessen einen eigenen Connect-Server betreiben. Connect hat drei Teile:

- **Mitteilungen.** Die App meldet ihr Apple-Push-Token bei Connect an und bekommt einen zufälligen Schlüssel zurück, den sie deinen gekoppelten Computern gibt. Ist ein Transkript fertig, bittet dein Computer Connect, über diesen Schlüssel eine Mitteilung zu senden. Die Mitteilung enthält keinen Transkript-Text; den Titel der Aufnahme setzt die App auf deinem Telefon ein. Connect speichert das Push-Token und einen Hash des Schlüssels, bis die App sich abmeldet.
- **Relay.** Können Telefon und Computer sich nicht direkt verbinden, läuft der verschlüsselte Verkehr über das Relay. Es kann ihn nicht lesen. Es sieht IP-Adressen, Datenmengen und Zeitpunkte, solange die Verbindung besteht, und speichert nichts davon.
- **Postfach.** Im Hintergrund lässt iOS Apps nur über einfaches HTTPS hochladen. Die App verschlüsselt die Aufnahme dann für deinen Computer und legt sie in einem Postfach auf Connect ab; dein Computer holt sie ab und legt das verschlüsselte Ergebnis für das Telefon zurück. Connect kann beides nicht entschlüsseln. Die Objekte werden spätestens nach 72 Stunden gelöscht, nach dem Abholen früher.

Connect protokolliert Fehler, keine IP-Adressen und keine Inhalte. Der Server steht in Deutschland.

Rechtsgrundlage: Erbringung des Dienstes, den du nutzt (Art. 6 Abs. 1 lit. b DSGVO).

## Dienste, die du selbst wählst

- **KI-Titel und Zusammenfassungen** (Desktop, aus in der Grundeinstellung): Transkripte gehen an den KI-Anbieter, den du einträgst, zu dessen Bedingungen.
- **Sprachmodelle** (Desktop): kommen von Hugging Face, das deine IP-Adresse sieht.
- **Update-Prüfung** (Desktop, nur wenn eingeschaltet): fragt GitHub nach der neuesten Version, GitHub sieht deine IP-Adresse.
- **Apple**: Mitteilungen stellt Apples Push-Dienst zu. Absturz- und Nutzungsdaten erreichen den Entwickler nur, wenn du in den iOS-Einstellungen dem Teilen mit App-Entwicklern zugestimmt hast.

## Stimmen anderer Menschen

Wer andere aufnimmt, braucht je nach Ort ihre Einwilligung. Dafür bist du verantwortlich.

## Demo-Server für die App-Prüfung

Für Apples App-Prüfung betreibt der Entwickler einen eigenen Demo-Computer. Ihn nutzen nur Geräte, die mit seinem Prüfcode gekoppelt sind. Er transkribiert die Aufnahmen, die er bekommt, und behält danach keine Kopie.

## Deine Rechte

Du kannst Auskunft über personenbezogene Daten verlangen, die der Entwickler über dich hat, sowie deren Berichtigung oder Löschung, und dich bei einer Datenschutzaufsicht beschweren. Da fast alles auf deinen eigenen Geräten bleibt, hat der Entwickler meist nichts außer einer Push-Anmeldung. Sie verschwindet, wenn die App sich abmeldet oder wenn Apple das Push-Token nach dem Löschen der App als ungültig meldet. Schreib an robin@nurrobin.de.

## Änderungen

Änderungen an dieser Seite stehen in der Versionsgeschichte dieser Datei im [NurVoice-Repository](https://github.com/NurRobin/NurVoice/commits/main/docs/privacy.de.md).
