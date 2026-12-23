# Änderungen

Eine Überschrift je Version. Der Abschnitt wird beim Release zur Beschreibung auf GitHub.

## Noch nicht veröffentlicht

- **Gestaltung:** überarbeitete Oberfläche in hell und dunkel, Kontomenü oben rechts (Konto, Verwaltung, Darstellung, Abmelden), „Bereiche“ in der Hauptnavigation, kürzere Upload-Seite, Ansicht und Angaben eines Eintrags nebeneinander.
- **Kontingent:** Jedes Konto darf höchstens 10 GB und 20 000 Einträge ablegen, einstellbar mit `KB_QUOTA_GB` und `KB_QUOTA_ENTRIES`. Ist der Datenträger fast voll, nimmt die App nichts Neues mehr an.
- **Eigenes Passwort:** Nach einem vom Admin gesetzten Passwort wählt die Person bei der Anmeldung zuerst ein eigenes.
- **Sicherheit:** Vorschaubilder bleiben nicht mehr im Browser-Speicher. Wird ein Passwort während einer laufenden Anmeldung geändert, gilt das alte nicht mehr. Die Anmeldebremse vergisst alte Fehlversuche nach einem Tag. Reste eines abgebrochenen Einspielens räumt der nächste Start weg.

## 0.1.0-alpha.1

Erste Vorabversion zum Ausprobieren, nur im internen Netz und nur mit Kopien: Die Originale bleiben, wo sie sind.

- **Ablage:** Dateien und Screenshots hochladen, automatisch einsortieren und taggen, eigene Regeln je Bereich, Ansicht für Bilder, PDF, Text, JSON und Outlook-Mails.
- **Suche:** über Titel, Angaben, Tags und Notizen, auf Wunsch auch im Inhalt von Dateien.
- **Suchfilter:** nach Art, Dokumentart, Bereich, Person, Tag und Datum; Suchen lassen sich als eigene Ansichten speichern.
- **Notizen:** Markdown mit Vorschau. Jedes Speichern legt eine Version an, mit Unterschied und Zurücksetzen; einzelne alte Versionen lassen sich endgültig löschen. Zwei Personen überschreiben sich nicht mehr still.
- **Benutzer und Bereiche:** private und geteilte Bereiche mit den Rollen Lesen, Schreiben und Verwalten.
- **Backup:** Datenbank und Dateien zusammen in der Verwaltung sichern, prüfen und herunterladen; einspielen per Befehl auf dem Server (`docs/betrieb.md`).
- **Sicherheit:** Datenbank und Dateien verschlüsselt, HTTPS von Anfang an, keine Verbindung nach außen.

Noch nicht dabei: zeitgesteuerte Backups, Boards.
