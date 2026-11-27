/// The short explanations behind the (i) next to settings and terms.
/// They are only shown on demand, never as text on a page.
enum Erklaerung {
    static let konflikte = "Wurde dieselbe Notiz auf zwei Geräten gleichzeitig geändert, bleiben beide Fassungen erhalten. Hier wählst du, welche gilt."
    static let abgleich = "Gleicht Titel, Notizen, Tags und Transkripte mit dem PC ab. Das passiert auch von selbst, wenn die App öffnet."
    static let zertifikat = "Der Fingerabdruck des PCs aus dem Koppeln. Das iPhone spricht nur mit dem PC, der ihn vorzeigt."
    static let iroh = "Verschlüsselte Direktverbindung zum PC, auch von unterwegs. Klappt kein direkter Weg, hilft ein Relay beim Verbinden; lesen kann es nichts."
    static let bruecke = "Geht kein direkter Weg zum PC, legt das iPhone die Aufnahme über Connect ab, und der PC holt sie dort. Sie ist Ende-zu-Ende-verschlüsselt wie auf jedem Weg; Connect sieht nur verschlüsselte Daten."
    static let modus = "Solo: halten für einen Schnipsel, tippen für eine lange Notiz. Gespräch: tippen startet und stoppt, ein PC kann als zweites Mikrofon dazukommen."
    static let vorab = "Gleich nach der Aufnahme schreibt das iPhone selbst einen schnellen Entwurf. Die genauere Fassung vom PC ersetzt ihn, sobald sie da ist. Nichts verlässt dafür das iPhone."
    static let wartendeUploads = "Kopien der Aufnahmen, die noch zum PC müssen. Sie verschwinden, sobald der PC sie hat."
    static let nurHier = "Audio, das noch keinen PC erreicht hat. Es wird nie freigegeben, bevor es sicher am PC liegt."
    static let freigebbar = "Audio, das sicher am PC liegt und abgeschrieben ist. Die Aufnahme und ihr Text bleiben, nur die Tondatei geht; abspielen geht dann vom PC aus."
    static let funkmikrofon = "Das iPhone wird zum Mikrofon am PC: Was du sprichst, schreibt der PC sofort ab, auf Wunsch direkt in seine Zwischenablage."
    static let zweitesMikrofon = "Das iPhone nimmt als zweite Spur zu einem Gespräch auf, das der PC aufnimmt. Beide Spuren werden zusammen abgeschrieben."

    // MARK: switches of the introduction (and pages 03 and 08)

    static let nurWlan = "Aufnahmen gehen nur im WLAN zum PC. Ist es aus, dürfen sie auch über Mobilfunk, bis zur Grenze in 03 übertragung (Standard 50 MB pro Aufnahme)."
    static let mobilfunkGrenze = "Größere Aufnahmen warten aufs WLAN. Eilige kannst du in der Sammlung trotzdem sofort senden."
    static let connect = "NurVoice Connect vermittelt, wenn iPhone und PC sich nicht direkt finden: Weckrufe, Relay und die Brücke. Ohne Eintrag gilt der Server, den der PC beim Koppeln mitgegeben hat. Wer selbst hostet, trägt hier seine Adresse ein."
    static let meldungen = "Der PC meldet über Connect, wenn ein Transkript fertig ist, und weckt die App für den Upload. Connect erfährt dabei nur eine zufällige Kennung, keinen Inhalt."
    static let relay = "Hilft beim Aufbau der verschlüsselten iroh-Verbindung, wenn iPhone und PC sich nicht direkt erreichen. Es leitet nur verschlüsselte Pakete weiter."
    static let weg = "Heimnetz: iPhone und PC im selben Netz. Adresse: über eine eingetragene URL. Direkt: verschlüsselte iroh-Verbindung von Gerät zu Gerät. Relay: dieselbe Verbindung, über ein Relay vermittelt. Brücke: abgelegt bei Connect, der PC holt ab. Verschlüsselt sind alle Wege."
    static let kiZusammenfassung = "Überblick, Aufgaben und offene Fragen schreibt das Sprachmodell auf deinem PC. Ob und mit welchem Modell, stellst du am PC ein. Das iPhone schickt dafür nichts an fremde Dienste."
    static let haptik = "Spürbare Rückmeldung für Tasten, Rad und Aufnahme, wie die Klänge am PC."
}
