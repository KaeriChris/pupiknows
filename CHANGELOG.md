# Änderungen

Eine Überschrift je Version. Der Abschnitt wird beim Release zur Beschreibung auf GitHub.

## 0.1.0-beta.4

Neuer Name, neue Suche. Update und Umstieg auf den neuen Namen: `docs/installation.md`. Vor dem Update ein Backup erstellen und herunterladen.

- **Neuer Name: Katzalog.** Die App hieß bisher Knowledgebase. Daten, Konten, Schlüssel und Backups bleiben, Einstellungen (`KB_…`) und Befehle auch. **Beim Update in `.env` die ganze Zeile `KB_IMAGE` ersetzen**, denn das Image liegt jetzt unter `ghcr.io/kaerichris/katzalog`. Unter dem alten Namen erscheinen keine Versionen mehr, auch nicht unter dem Tag `beta`. Einzelheiten: `docs/installation.md`, „Von Knowledgebase zu Katzalog“.
- **Karten verknüpfen:** Eine Karte lässt sich mit Notizen und Dateien verknüpfen, gesucht wird direkt von der Karte aus. Notizen und Dateien zeigen unter „Verwendet in“, welche Karten sie nutzen, das Board zeigt die Zahl der Verknüpfungen. Eine Verknüpfung gibt keine Rechte: Zu sehen ist sie nur für Personen, die beide Seiten öffnen dürfen.
- **Ähnliche Inhalte (experimentell):** Unter den Treffern zeigt die Suche bis zu fünf Einträge, die vom selben handeln, auch wenn keines der Suchwörter darin steht. Dazu gibt es an Dateien, Notizen und Karten „Ähnliche Einträge“. Ein kleines Sprachmodell rechnet das im Container aus, nichts verlässt den Server. Verglichen wird nur, was ohnehin gespeichert ist; bei „Ohne Auslesen“ zählen allein die Angaben. Nach dem Update liest die App vorhandene Einträge im Hintergrund ein, bei vielen dauert das Stunden. Das Image wird dadurch etwa 135 MB größer. Admins können die Funktion unter „Einstellungen“ ausschalten.
- **Suchkatze:** Solange gesucht wird, wühlt eine Katze in den Akten. Im Kontomenü lässt sie sich abstellen, mit reduzierter Bewegung sitzt sie still.
- **Suche ohne Spuren:** Suchwörter und Filter stehen nicht mehr in der Adresse und damit nicht mehr im Browserverlauf oder im Protokoll eines Proxys. Aus einem Eintrag geht es zurück zur Suche und weiter zu den Suchen davor, höchstens drei Schritte. Die App merkt sich das nur kurz im Arbeitsspeicher. Gespeicherte Ansichten bleiben erhalten. Lesezeichen auf eine Suche öffnen nur noch die leere Suchseite; dafür gibt es die Ansichten.
- **„Ohne Auslesen“** heißt jetzt, was bisher „top secret“ hieß. Direkt am Haken steht, was er bewirkt. Am Verhalten ändert sich nichts.

Noch nicht dabei: zeitgesteuerte Backups.

## 0.1.0-beta.3

Vor allem Schutz vor Datenverlust und vor dem Aussperren. Vor dem Update ein Backup erstellen und herunterladen.

- **Verwaltung fragt nach dem Passwort:** Liegt die letzte Eingabe mehr als 15 Minuten zurück, muss man es vor dem Öffnen der Verwaltung noch einmal eingeben.
- **Dateien bleiben beim Rückweg erhalten:** Kennt die Datenbank eine Datei nicht, löscht die App sie nicht mehr sofort beim Start, sondern frühestens nach 30 Tagen. Wer auf eine Version bis `0.1.0-beta.2` zurückgeht, braucht die ergänzten Befehle in `docs/installation.md` („Zurück auf die alte Version“).
- **Nummern werden nicht wiederverwendet:** Ein altes, noch offenes Formular trifft nie mehr einen Eintrag, der inzwischen neu angelegt wurde.
- **Anmelden und Entsperren:** Fehlversuche von einer Adresse sperren andere nicht mehr aus. Browser, in denen man sich schon einmal angemeldet hat, haben eine eigene Bremse, bis das Passwort wechselt. Wechselnde IPv6-Adressen umgehen die Bremse nicht mehr.
- **Entsperren nach einem Update** läuft zu Ende, auch wenn die Umstellung der Datenbank länger dauert.
- **Verbindungen:** Wer eine Antwort anfordert und nicht abnimmt, verliert die Verbindung nach 90 Sekunden, sofern darauf nichts anderes läuft.
- **Notizen und Karten** lassen sich nur noch über ihre eigenen Seiten löschen und nicht mehr mit einer selbst gebauten Anfrage verschieben. Offene Boards bleiben so immer aktuell.
- **Hilfsprozess:** Liefert er zu viel, endet er sofort statt erst nach dem Zeitlimit.

Noch nicht dabei: zeitgesteuerte Backups, Karten mit Notizen und Dateien verknüpfen.

## 0.1.0-beta.2

Boards sind da. Update von `0.1.0-beta.1`, Backup, Einspielen und Rückweg sind am Container durchgespielt. Vor dem Update ein Backup erstellen und herunterladen.

- **Boards:** neu im Arbeitsbereich, mit Listen und Karten zum Ziehen (Maus und Touch) oder per Formular. Karten haben Beschreibung, Termin, Zuständige, Checkliste und Tags, lassen sich als erledigt markieren und stehen in der Suche. Rechte kommen wie überall vom Bereich.
- **Kommentare:** an jeder Karte, in Markdown. Ändern kann sie nur, wer sie geschrieben hat, löschen auch, wer den Bereich verwaltet.
- **Live:** Offene Boards zeigen Änderungen anderer sofort. Karten und Notizen melden Änderungen und zeigen, wer sie gerade bearbeitet.
- **Kontingent:** Admins ändern Speicher und Zahl der Einträge je Konto in der Verwaltung unter „Einstellungen“, ohne Neustart. `KB_QUOTA_GB` und `KB_QUOTA_ENTRIES` sind jetzt die Vorgabe, solange dort nichts eingetragen ist.
- **Signatur:** Das Image ist jetzt signiert. Wer will, kann damit prüfen, dass es aus diesem Repository stammt (`docs/betrieb.md`, „Versionen und Releases“).

Noch nicht dabei: zeitgesteuerte Backups, Karten mit Notizen und Dateien verknüpfen.

## 0.1.0-beta.1

Erste Version für echte Daten, weiter nur im internen Netz. Einspielen eines Backups, Update und Rückweg sind am Container durchgespielt. Vor dem Update von der Alpha ein Backup erstellen und herunterladen.

- **Anleitung:** neu mit Installation, Betrieb hinter einem Reverse Proxy, Update, Rückweg auf die alte Version und Umzug auf einen neuen Server (`docs/installation.md`), dazu eine Übersicht aller Schlüssel und Verfahren (`docs/kryptografie.md`).
- **Schutz der Dateien:** Fehlt die Datenbank oder ist sie leer, startet die App nicht mehr mit einer neuen. Vorher hätte sie beim Aufräumen alle abgelegten Dateien gelöscht.
- **Einspielen:** klare Meldung, wenn die Backup-Datei fehlt oder nicht lesbar ist.
- **Protokoll:** Unbekannte Namen aus der Anmeldung stehen nicht mehr im Log, es könnte ein vertipptes Passwort sein. Abgelehnte Anfragen hinter einem Reverse Proxy stehen mit der Adresse des Geräts im Log, nicht nur mit der des Proxys.
- **Umlaute:** Textdateien aus Windows (Windows-1252, UTF-16) und ältere Outlook-Nachrichten werden richtig gelesen. Schon gelesene Texte liest die App nach dem Update von selbst neu.
- **Mail-Anhänge:** Reicht das Kontingent nicht, steht das an der Nachricht, und die App holt die Anhänge später nach, ohne Neustart.
- **Verbindungen:** Ein einzelner Rechner kann nicht mehr alle Plätze belegen; ungenutzte Verbindungen enden nach 2 Minuten.
- **Zertifikat:** Das selbst signierte Zertifikat erneuert sich auch ohne Neustart.
- **Speicher:** `compose.yaml` erlaubt jetzt 2 GB statt 1 GB. Wird es trotzdem knapp, endet der Hilfsprozess und nicht die App. Eine eigene `compose.yaml` bitte anpassen.
- **Oberfläche:** Nach einem Update lädt der Browser immer die passende Gestaltung.
- **Kontingent:** Speichern bleibt auch mit sehr vielen Notiz-Versionen schnell.

Noch nicht dabei: zeitgesteuerte Backups, Boards.

## 0.1.0-alpha.1

Erste Vorabversion zum Ausprobieren, nur im internen Netz und nur mit Kopien: Die Originale bleiben, wo sie sind.

- **Ablage:** Dateien und Screenshots hochladen, automatisch einsortieren und taggen, eigene Regeln je Bereich, Ansicht für Bilder, PDF, Text, JSON und Outlook-Mails.
- **Suche:** über Titel, Angaben, Tags und Notizen, auf Wunsch auch im Inhalt von Dateien.
- **Suchfilter:** nach Art, Dokumentart, Bereich, Person, Tag und Datum; Suchen lassen sich als eigene Ansichten speichern.
- **Notizen:** Markdown mit Vorschau. Jedes Speichern legt eine Version an, mit Unterschied und Zurücksetzen; einzelne alte Versionen lassen sich endgültig löschen. Zwei Personen überschreiben sich nicht mehr still.
- **Benutzer und Bereiche:** private und geteilte Bereiche mit den Rollen Lesen, Schreiben und Verwalten. Nach einem vom Admin gesetzten Passwort wählt die Person zuerst ein eigenes.
- **Oberfläche:** hell und dunkel, auch für schmale Bildschirme.
- **Kontingent:** Jedes Konto darf höchstens 10 GB und 20 000 Einträge ablegen, einstellbar mit `KB_QUOTA_GB` und `KB_QUOTA_ENTRIES`. Ist der Datenträger fast voll, nimmt die App nichts Neues mehr an.
- **Backup:** Datenbank und Dateien zusammen in der Verwaltung sichern, prüfen und herunterladen; einspielen per Befehl auf dem Server (`docs/betrieb.md`).
- **Sicherheit:** Datenbank und Dateien verschlüsselt, HTTPS von Anfang an, keine Verbindung nach außen.

Noch nicht dabei: zeitgesteuerte Backups, Boards.
