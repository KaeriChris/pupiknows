# Katzalog – Betrieb

Was die App tut, alle Einstellungen und ihre Schutzmaßnahmen, zum Nachschlagen. Einrichten, aktualisieren, sichern und einspielen Schritt für Schritt: [`installation.md`](installation.md). Verfahren und Schlüssel im Überblick: [`kryptografie.md`](kryptografie.md).

## Mini-Demo zum Ausprobieren

Nur zum Testen, **nie mit echten Daten**: Die Demo-Konten haben bekannte Passwörter. Das normale Image enthält den Demo-Modus nicht (Cargo-Feature `demo`, nur über `compose.demo.yaml` gebaut).

Voraussetzung: Docker mit Compose-Plugin (unter Debian z. B. `docker.io` und `docker-compose`, oder Docker Engine).

1. Repo holen: `git clone https://github.com/KaeriChris/katzalog.git` und in den Ordner wechseln.
2. Starten: `docker compose -f compose.demo.yaml up --build` (der erste Bau dauert einige Minuten).
3. Im Browser **https://localhost:8443** öffnen, die Zertifikatswarnung bestätigen (selbst signiert) und anmelden als **anna** / `demo-anna-2026` (Admin) oder **ben** / `demo-ben-2026`.

Läuft Docker auf einem anderen Rechner als der Browser: per SSH-Tunnel verbinden, z. B. `ssh -L 8443:127.0.0.1:8443 server`, dann ebenfalls https://localhost:8443.

Was drin ist:

- Bereiche **Familie** (Ben darf nur lesen) und **Garten** (Ben darf mitschreiben), dazu je ein privater Bereich.
- Familie: Stromrechnung (PDF) im freien Ordner *Rechnung › 2025 › Strom*, Mietvertrag mit Beschreibung, ein Kontoauszug mit Haken **Ohne Auslesen** (kein Textauszug).
- Garten: Pflanzplan (JSON-Ansicht), ein Bild und das Board *Gartenjahr*. Anna privat: eine Einkaufsliste unter „Noch nicht eingeordnet“. Ben privat: ein Bild.

Zum Ausprobieren: hochladen mit „Speichern unter“, als Ben in *Familie* nichts ändern können, PDF- und JSON-Ansicht, Ordner anlegen, unter *Verwaltung › Ablage* die Grundstruktur ändern.

Beenden mit Strg+C. Alles wieder löschen (Volume mit Schlüssel und Daten): `docker compose -f compose.demo.yaml down -v`. Der Port hängt nur an 127.0.0.1, die Demo ist also nur auf dem eigenen Rechner erreichbar.

## Konfiguration

Alle Einstellungen kommen aus Umgebungsvariablen. Ungültige Werte verhindern den Start (die App rät nie). Mit `compose.yaml` kommen sie in die `.env` daneben; `KB_LISTEN`, `KB_DATA_DIR` und `KB_MASTER_KEY_FILE` sind dort fest und lassen sich so nicht ändern.

| Variable | Standard | Bedeutung |
| --- | --- | --- |
| `KB_LISTEN` | `0.0.0.0:8080` | Adresse im Container |
| `KB_DATA_DIR` | `/data` | Datenverzeichnis (Volume) |
| `KB_SUBTITLE` | leer | Untertitel neben „Katzalog“ (max. 80 Zeichen) |
| `KB_ALLOWED_NETWORKS` | leer | **zusätzliche** erlaubte Netze, kommagetrennt (CIDR oder Einzeladresse) |
| `KB_TRUSTED_HOSTS` | leer | erlaubte Hostnamen zusätzlich zu `localhost` und IP-Adressen |
| `KB_TRUSTED_PROXIES` | leer | Reverse Proxys, deren `X-Forwarded-For` ausgewertet wird |
| `KB_TRUST_GATEWAY` | `false` | Standard-Gateway des Containers nicht sperren (siehe unten) |
| `KB_TLS` | `self-signed` | `self-signed`, `files` (eigenes Zertifikat) oder `off` (nur HTTP, nur zusammen mit `KB_TRUSTED_PROXIES`) |
| `KB_TLS_CERT_FILE`, `KB_TLS_KEY_FILE` | leer | PEM-Dateien bei `KB_TLS=files` |
| `KB_KEY_MODE` | `file` | `file` (Schlüsseldatei) oder `passphrase` (Tresor-Modus, siehe unten) |
| `KB_MASTER_KEY_FILE` | `/run/secrets/kb_master_key` | Pfad der Schlüsseldatei |
| `KB_MAX_CONNECTIONS` | `256` | gleichzeitige Verbindungen; je Adresse höchstens ein Viertel davon |
| `KB_SESSION_IDLE_HOURS` | `12` | Abmeldung nach so vielen Stunden ohne Aktivität (1–168) |
| `KB_SESSION_MAX_DAYS` | `14` | Abmeldung spätestens nach so vielen Tagen (1–90) |
| `KB_QUOTA_GB` | `10` | Speicher je Konto in GB (1–100000); Vorgabe, die Verwaltung kann sie ändern |
| `KB_QUOTA_ENTRIES` | `20000` | Dateien, Notizen und Karten je Konto (1–10000000); Vorgabe, die Verwaltung kann sie ändern |
| `KB_LOG` | `info` | Log-Stufe (`error`, `warn`, `info`, `debug`) |

## Einrichtung

Beim ersten Start gibt es **kein Konto und kein Standard-Passwort**. Die App schreibt einen Einmal-Code ins Log (`Einrichtungs-Code: XXXX-XXXX-XXXX`). Wer ihn im Browser eingibt, kommt in den Assistenten:

1. Einmal-Code aus dem Log
2. Untertitel (optional; ist `KB_SUBTITLE` gesetzt, gilt dieser)
3. Admin-Konto (Benutzername, Anzeigename, Passwort)
4. Erlaubte Netze und Hostnamen: die festen Werte aus der `.env` werden angezeigt, weitere lassen sich ergänzen (siehe unten)
5. Schlüssel-Modus: Hinweis auf die Schlüsseldatei oder, im Tresor-Modus, die Passphrase setzen
6. Zusammenfassung, dann „Einrichtung abschließen“

Erst der letzte Schritt speichert etwas, danach ist der Admin angemeldet. Der Code gilt bis zum Abschluss der Einrichtung oder bis zum Neustart; Fehlversuche bremst die App pro Adresse (siehe „Bremse“). Ein angefangener Assistent verfällt nach einer Stunde; wer den Code erneut eingibt, ersetzt einen laufenden Assistenten.

### Zusätzliche Netze und Hostnamen

Im Assistenten ergänzte Netze und Hostnamen landen in `/data/settings/access` (Klartext, nur für die App lesbar), nicht in der verschlüsselten DB. So gelten sie schon beim Start, auch im gesperrten Tresor-Modus, und neue Hostnamen kommen ins selbst signierte Zertifikat (beim nächsten Neustart). Sie **ergänzen** `KB_ALLOWED_NETWORKS` und `KB_TRUSTED_HOSTS`, entfernen nie etwas; es gelten dieselben Regeln (Netze mindestens `/8` bzw. `/32`, höchstens 32 Einträge je Liste). Ist die Datei kaputt, startet die App nicht. Zurücksetzen: Datei löschen und neu starten.

## Anmeldung und Sitzungen

- **Passwörter:** 15 bis 128 Zeichen, keine Pflicht zu Sonderzeichen; abgelehnt werden häufige Passwörter (mitgelieferte Liste, offline), Passwörter mit dem Benutzernamen oder „Katzalog“ (auch dem früheren Namen „Knowledgebase“) und Wiederholungen eines Zeichens. Gespeichert als Argon2id (46 MiB, 1 Durchlauf).
- **Bremse:** Nach 3 Fehlversuchen von einer Adresse wächst deren Wartezeit (1 s, 2 s, 4 s … bis 15 Minuten). Zusammengezählt wird außerdem je Konto (nach 100 Fehlversuchen, höchstens 1 Minute) und je IPv6-Netz `/64` (nach 100, höchstens 5 Minuten): Das bremst Raten von vielen Adressen aus, ohne dass eine einzelne Adresse ein Konto sperren kann. Jeder Versuch zählt schon vor der Prüfung, damit gleichzeitige Anfragen nicht durchrutschen. Eine erfolgreiche Anmeldung setzt nur den Zähler des Kontos zurück, nicht den der Adresse. Nach 24 Stunden ohne neuen Versuch beginnt ein Zähler von vorn. Meldung und Antwortzeit sind für unbekannte und bekannte Konten gleich. Die Bremse liegt nur im Speicher und beginnt nach einem Neustart von vorn.
- **Bekannte Geräte:** Nach der ersten Anmeldung merkt sich die App den Browser (Cookie `__Host-kb_device`, 180 Tage ab der letzten Anmeldung, höchstens 20 je Konto). Dort zählen nur noch die eigenen Fehlversuche; wer von anderswo rät, hält die rechtmäßige Person also nicht auf. Ohne Passwort kommt mit dem Cookie niemand hinein. Ein neues Passwort macht alle anderen Geräte des Kontos wieder unbekannt. Bekannte Grenze: In einem neuen Browser kann die Anmeldung stocken, solange viele Adressen gleichzeitig dasselbe Konto angreifen oder ein Rechner im selben IPv6-Netz seine Adresse ständig wechselt. Die Adressen stehen im Log; im zweiten Fall hilft es, die App über IPv4 aufzurufen.
- **Eigenes Passwort:** Setzt ein Admin das Passwort (neues Konto oder zurückgesetzt), gilt es nur für den Einstieg. Nach der Anmeldung geht nichts anderes, als ein eigenes zu wählen oder sich abzumelden.
- **Sitzungen:** Cookie `__Host-kb_session` (Secure, HttpOnly, SameSite=Lax), in der DB nur als SHA-256-Hash. Abmelden löscht die Sitzung serverseitig. Unter **Konto** sieht jeder seine Geräte und letzten Anmeldeversuche, kann einzelne oder alle anderen Geräte abmelden und das Passwort ändern (danach enden alle anderen Sitzungen).
- **CSRF:** Jedes Formular trägt ein Token der Sitzung; zusätzlich lehnt die App ändernde Anfragen ab, deren `Sec-Fetch-Site` nicht `same-origin` ist (ältere Browser: `Origin` muss zum Host passen).

## Verwaltung (Admins)

Unter **Verwaltung** (nur für Admins, auch serverseitig geprüft):

- **Passwort bestätigen:** Liegt die letzte Eingabe des eigenen Passworts mehr als 15 Minuten zurück (die Anmeldung zählt mit), fragt die Verwaltung vor dem Öffnen noch einmal danach. Formulare auf einer schon offenen Seite nimmt sie bis 30 Minuten danach an. Ein vergessenes offenes Fenster reicht so nicht, um Konten oder Einstellungen zu ändern. Beim Bestätigen bekommt die Sitzung ein neues Token.
- **Benutzer:** Konten anlegen (mit erstem Passwort nach denselben Regeln), zum Admin machen oder Rechte entziehen, sperren (beendet alle Sitzungen) und entsperren, alle Sitzungen beenden, ein neues Passwort setzen (beendet die Sitzungen des Kontos) und löschen (nur mit Bestätigung; Profilbild, Sitzungen und Anmeldeprotokoll werden mitgelöscht).
- **Schutzregeln:** Das eigene Konto lässt sich dort weder sperren, löschen noch herabstufen, und es bleibt immer mindestens ein aktiver Admin.
- **Backup:** siehe „Backup“.
- **Einstellungen:** Untertitel (falls nicht per `KB_SUBTITLE` fest), zusätzliche Netze und Hostnamen (wie im Assistenten, wirken sofort), Speicher je Konto und das Logo.

## Bereiche und Rollen

- **Privater Bereich:** Jedes Konto hat genau einen, angelegt zusammen mit dem Konto. Nur der Besitzer hat Zugriff; Mitglieder lassen sich dort nicht hinzufügen (auch in der DB per Trigger gesperrt). Wird das Konto gelöscht, verschwindet der private Bereich mit.
- **Geteilte Bereiche:** Jedes Konto kann unter **Bereiche** welche anlegen und hat darin die Rolle **Verwalten**. Rollen: **Lesen** (Inhalte ansehen), **Schreiben** (Inhalte anlegen und ändern), **Verwalten** (zusätzlich Mitglieder, Name, Löschen). Ein Bereich behält immer mindestens eine Person mit „Verwalten“.
- **Rechteprüfung:** zentral auf dem Server, bei jedem Zugriff, im selben DB-Schritt wie die Änderung. Wer keinen Zugriff hat, bekommt „nicht gefunden“ (404), so lässt sich nicht erraten, welche Bereiche es gibt; wer Mitglied ist, aber die Rolle nicht hat, bekommt 403.
- **Admins** haben in Bereichen keine Sonderrechte, mit einer Ausnahme: Sie entscheiden Regelkonflikte geteilter Bereiche (siehe „Regeln“), ohne dabei Dateien oder Regelnamen zu sehen. Unter **Verwaltung → Bereiche** sehen sie nur Namen, Mitgliederzahl und Verwalter der geteilten Bereiche, keine Inhalte und keine privaten Bereiche. Hat ein Bereich niemanden Aktives mehr mit „Verwalten“ (Konto gelöscht oder gesperrt), kann ein Admin einem **vorhandenen** aktiven Mitglied die Verwaltung geben, aber nicht sich selbst und keinem Konto, das noch nicht Mitglied ist; so kommt niemand neu an Inhalte. Ein Bereich ohne Mitglieder lässt sich löschen. Beides wird protokolliert. Bekannte Grenze: Ein Admin kann Passwörter zurücksetzen und sich damit als jemand anderes anmelden; das merkt die betroffene Person, weil ihr Passwort danach nicht mehr geht.

## Hochladen (Ablage)

Unter **Ablage** gibt es ein großes Feld: Dateien hineinziehen, anklicken und auswählen oder einen Screenshot mit **Strg+V** einfügen. Mehrere Dateien auf einmal gehen, jede bis **100 MB**. Eingefügte Screenshots ohne eigenen Namen heißen „Screenshot Datum Uhrzeit“; eingefügte Dateien behalten ihren Namen.

- **Speichern unter** ist Pflicht: ein Bereich mit Recht „Schreiben“ (dann automatisch: Regeln wählen die Dokumentart, die Datei kommt in deren festen Ordner) oder ein freier Ordner darin. Dazu optional Dokumentart und Datum; ein freier Ordner gibt seine Dokumentart und sein Jahr vor (ohne Datum gilt sein Jahr, ein Datum aus einem anderen Jahr wird abgewiesen). Wird ein Upload ohne JavaScript abgewiesen, bleiben die Angaben samt Haken stehen. Die Angaben gelten für alle Dateien des Uploads. Ist der Ordner inzwischen gelöscht, landet die Datei unter „Noch nicht eingeordnet“; Dokumentart und Datum bleiben erhalten.
- **Ohne Auslesen:** Haken beim Hochladen oder auf der Eintragsseite. Die Datei wird normal abgelegt, aber nie maschinell gelesen: kein Textauszug, keine Volltextsuche, kein OCR, keine Inhaltsregeln. Ein schon gelesener Text wird gelöscht, sobald nur noch solche Einträge die Datei nutzen. Vorschaubilder von Bildern entstehen weiter (das ist kein Lesen von Text). Gefunden wird sie über Titel, Ordner, Dokumentart, Datum, Absender (bis 200 Zeichen) und Beschreibung (bis 2000 Zeichen).
- Nach dem Hochladen führt der Name jeder Datei direkt zu ihrem Eintrag.
- Ohne JavaScript funktioniert das normale Formular (bis 20 Dateien, zusammen bis 512 MB je Anfrage).
- Die Dateiart wird am Inhalt erkannt (PNG, JPG, GIF, WebP, PDF, ZIP), nie an Endung oder Browser-Angabe. Text, JSON und Outlook-Nachrichten kommen beim Lesen dazu (siehe „Lesemodi und Text aus Dateien“).
- Gleiche Dateien meldet die App als Hinweis, aber nur, wenn der vorhandene Eintrag in einem Bereich liegt, den man lesen darf.
- Eine Upload-Anfrage darf 30 Minuten dauern, alle anderen 30 Sekunden.

## Noch nicht eingeordnet, Galerie und Ansicht

- **Noch nicht eingeordnet:** ältere Einträge ohne Ort und Uploads, deren Ordner beim Speichern weg war. Auf der Eintragsseite einordnen. Setzt eine Regel eine Dokumentart, ordnet sie auch solche Dateien ein.
- **Galerie:** alle Bilder aus Bereichen, die man lesen darf. Die Seite eines Bereichs listet seine Einträge.
- **Vorschaubilder:** Für PNG, JPG und WebP erzeugt der isolierte Hilfsprozess im Hintergrund zwei neu kodierte PNGs ohne Metadaten (bis 320 und bis 1600 Pixel). Sie liegen in der verschlüsselten DB und gehören zur Datei, nicht zum Eintrag. Ist eine Datei kein lesbares Bild, wird das vermerkt und nicht erneut versucht. Das Original wird nie im Browser angezeigt.
- **Herunterladen:** Dateien kommen immer als Download (`application/octet-stream`, `Content-Disposition: attachment` mit sauber kodiertem Namen), nie mit dem gespeicherten Typ. Datei- und Vorschau-Antworten haben eine eigene CSP mit `sandbox`. Eine Datei wird vor dem Senden vollständig geprüft und dann blockweise entschlüsselt, sie liegt nie ganz im Speicher. Gleichzeitig laufen höchstens 32 Downloads, je Konto höchstens 6; weitere warten bis zu 10 Sekunden und bekommen dann eine Meldung. Holt der Browser 60 Sekunden lang nichts ab oder lädt er im Mittel langsamer als 16 KB pro Sekunde, endet der Download.
- **Löschen:** nur mit Häkchen zur Bestätigung. Die Datei verschwindet aus der Ablage, sobald kein Eintrag sie mehr nutzt; ihre Vorschauen gehen mit. Bricht das ab, holt es der nächste Start nach.
- **Nummern** in Adressen (`/eintrag/7`, auch Bereiche, Konten, Boards, Regeln) vergibt die App nie ein zweites Mal. Eine Seite, die noch offen ist, während etwas gelöscht wird, trifft mit ihrem Formular also nie etwas Neues.
- **Unbekannte Dateien:** Liegen beim Start Dateien in der Ablage, die die Datenbank nicht kennt (nach einem Absturz oder wenn eine ältere Datenbank zurückgelegt wurde), meldet das Log ihre Zahl. Gelöscht werden sie erst beim ersten Start, der mindestens 30 Tage nach dem ersten Fund liegt.

## Ordner und Dokumentarten

Jeder Bereich hat eine Ablage mit Ordnern.

- **Grundstruktur:** feste Ebenen unter jedem Bereich, Standard *Dokumentart › Jahr*. Der Admin wählt sie unter *Verwaltung › Ablage* (auch *Jahr › Dokumentart*, nur eine Ebene oder keine). Eine Änderung gilt für alles, was danach eingeordnet wird; vorhandene Ordner bleiben und lassen sich weiter als Ziel wählen, solange Dokumentart und Jahr passen.
- **Feste Ordner** entstehen von selbst beim Einordnen. Ihr Name kommt aus der Dokumentart bzw. dem Jahr (aus dem Datum des Dokuments, ohne Datum aus dem Ordner, in dem die Datei schon liegt, sonst dem Ablagedatum). Umbenennen lassen sie sich nur über die Dokumentart; leere feste Ordner lassen sich löschen.
- **Freie Ordner** legen alle mit „Schreiben“ unterhalb der festen Ebenen an (bis 12 Ebenen tief, Namen bis 64 Zeichen). Löschen geht nur, wenn ein Ordner leer ist.
- **Dokumentarten** pflegt nur der Admin. Vorgegeben sind Rechnung, Vertrag, Brief, Bescheid und Sonstiges. Löschen geht nur, solange nichts die Dokumentart nutzt, auch keine Regel.
- **Einordnen** auf der Eintragsseite: Dokumentart, Datum, Absender, Beschreibung und „Ohne Auslesen“ ändern, danach optional einen freien Ordner darunter. Bleiben Dokumentart und Datum gleich, bleibt auch der Ordner. Nach einer neuen Grundstruktur steht der neue feste Ordner in der Auswahl „Ordner“ und entsteht, wenn man ihn wählt. Beim Verschieben in einen anderen Bereich landet ein eingeordneter Eintrag im passenden festen Ordner dort.
- Rechte wie bei Einträgen: Ordner sieht, wer den Bereich lesen darf; ändern braucht „Schreiben“.

## Lesemodi und Text aus Dateien

Dateien werden abgelegt und sortiert, nicht abgeschrieben. Das Original bleibt immer erhalten und lässt sich ansehen, drucken und herunterladen. Es gibt drei Modi:

- **Standard:** Der Inhalt wird nach dem Hochladen einmal gelesen und danach verworfen, nichts davon wird gespeichert. Gelesen wird nur, wenn es etwas zu tun gibt: eine aktive Regel im Bereich braucht den Inhalt und ihre übrigen Bedingungen (Typ, Dateiname, Absender) passen schon, oder bei einer Outlook-Nachricht fehlt der Absender (er wird aus dem Kopf übernommen). Dazu werden Nachrichten erkannt und ihre Anhänge gelöst. Die Upload-Seite sagt das in einem Hinweis mit „?“.
- **Typ ohne Inhaltssuche:** Text und JSON, deren Typ beim Hochladen nicht am Inhalt erkennbar ist, zeigen den Typ „nach Endung“; bestätigt wird er erst, wenn die Inhaltssuche den Text liest.
- **Inhaltssuche aktiviert:** Haken „Inhaltssuche für diesen Upload AKTIVIEREN“ beim Hochladen oder „Inhaltssuche aktivieren“ auf der Eintragsseite (Rolle „Schreiben“). Dann liest der Hilfsprozess den Text im Hintergrund und speichert ihn verschlüsselt; die Eintragsseite zeigt den Anfang (3000 Zeichen), die Suche nutzt ihn. „Inhaltssuche deaktivieren“ löscht den gespeicherten Text, sobald kein anderer Eintrag derselben Datei ihn mit Inhaltssuche braucht. Anhänge einer Nachricht übernehmen die Einstellung der Nachricht.
- **Ohne Auslesen:** nie gelesen (siehe „Hochladen“). Die Inhaltssuche ist dann aus und lässt sich nicht einschalten; wer den Haken später wieder entfernt, schaltet sie bei Bedarf neu ein.

Gelesen werden TXT (auch `.md`, `.csv`, `.log`, `.yaml`, `.xml` und ähnliche), JSON, PDF und Outlook-Nachrichten (`.msg`), immer im isolierten Hilfsprozess.

- **Mail anzeigen und drucken:** Bei Outlook-Nachrichten zeigt „Mail anzeigen und drucken“ Kopf, Text und Anhänge als druckbare Seite (Drucken über den Browser). Die Ansicht entsteht bei jedem Aufruf im Hilfsprozess aus dem Original und wird nicht gespeichert; höchstens zwei gleichzeitig. Gerendert wird nur Text, kein HTML der Mail. Bei „Ohne Auslesen“ kommt vorher bei jedem Öffnen eine Warnung: Erst nach „Einmalig lesen und anzeigen“ (POST mit CSRF-Schutz) liest ein eigener Hilfsprozess die Nachricht, endet danach, und nichts wird gespeichert; „Abbrechen“ liest nichts.

- **Welche Art gelesen wird:** PDF nur, wenn der Inhalt ein PDF ist. Text und JSON nur bei passender Endung und wenn der Inhalt nicht als Bild, ZIP oder PDF erkannt wurde. Was dann doch kein Text ist (Null-Bytes) oder kein gültiges JSON, wird abgelehnt. Ein Bild mit der Endung `.txt` wird also nie als Text gelesen. `.msg` nur, wenn der Inhalt eine Compound-Datei (OLE2) ist und Nachrichten-Eigenschaften hat.
- **Outlook-Nachrichten:** eigener, schmaler Leser nach MS-OXMSG. Gelesen werden nur Betreff, Absender, Empfänger (An, Cc), Sendezeit (UTC) und der Text; Kopfzeilen bleiben einzeilig. Fehlt der Klartext, wird der Text aus dem HTML-Teil gewonnen (eigener Leser: Tags, Skripte und Stile fallen weg, nichts wird nachgeladen), sonst aus dem komprimierten RTF (entpackt bis 32 MB, nur Text, Bilder und Objekte fallen weg). Weitergeleitete Nachrichten werden nicht gelesen. Mit Haken **Ohne Auslesen** wird auch eine Nachricht nie gelesen, nur heruntergeladen.
- **Anhänge von Outlook-Nachrichten:** Datei-Anhänge löst der Hilfsprozess aus der Nachricht und legt jeden als eigenen Eintrag im selben Bereich und Ordner ab (Dokumentart, Datum und Einordnung wie die Nachricht). Die Nachricht zeigt eine Karte „Anhänge“, jeder Anhang verweist mit „Anhang von“ zurück. Der Name kommt aus der Nachricht, nur der letzte Pfadteil, ohne versteckte Zeichen, höchstens 200 Zeichen; der Typ wird wie beim Hochladen am Inhalt erkannt. Grenzen: höchstens 64 Anhänge und 64 MB zusammen je Nachricht, nur eine Ebene (Anhänge in Anhängen werden nicht weiter zerlegt), gleiche Dateien nur einmal. Reicht das Kontingent des Kontos nicht für alle, legt die App keinen ab, zeigt an der Nachricht einen Hinweis und holt sie nach, sobald genug frei ist und jemand die Nachricht oder die Ablage öffnet. Nach einem Zeitlimit oder Lesefehler versucht sie es frühestens nach einer Stunde wieder, mit „Regeln erneut anwenden“ sofort. Eingebettete Nachrichten und OLE-Objekte werden übersprungen. Bei **Ohne Auslesen** wird nichts gelöst. Gelöste Anhänge bleiben eigene Einträge, auch wenn die Nachricht später gelöscht wird.
- **Zeichensatz:** Textdateien als UTF-8 oder, mit Startmarke (BOM), als UTF-16. Was kein gültiges UTF-8 ist, liest die App als Windows-1252, so speichert Excel CSV-Dateien häufig. Ältere Outlook-Nachrichten ohne Unicode liest sie mit der Codepage, die in der Nachricht steht.
- **Grenzen:** höchstens 4 MB Text je Datei, bei `.msg` je Kopffeld 64 KB, JSON bis 128 Ebenen tief, Steuerzeichen werden zu Leerzeichen. Es gelten die Grenzen des Hilfsprozesses (Speicher, CPU-Zeit, 30 Sekunden, kein Netz, Seccomp).
- **Speicher:** Nur mit Inhaltssuche. Der Text liegt in der verschlüsselten DB und gehört zur Datei, nicht zum Eintrag. Kaputte, verschlüsselte oder eingescannte PDFs (ohne Textebene) werden als „kein Text“ vermerkt. Texterkennung in Bildern (OCR) ist geplant.

## Regeln (Sortieren und Taggen)

Regeln gehören zu einem Bereich und gelten für Dateien dort; anlegen, ändern und löschen darf, wer im Bereich „Verwalten“ hat (Bereichsseite › „Regeln zum Sortieren und Taggen“). Höchstens 100 je Bereich.

- **Wenn:** alle gesetzten Bedingungen. Inhalt (eines der Wörter, alle Wörter, genauer Wortlaut, regulärer Ausdruck; Groß/Klein egal, Wörter als ganze Wörter), Dateityp (PDF, Text, JSON, Outlook-Nachricht, Bild), Teil des Dateinamens, Teil des Absenders. Ohne Bedingung trifft eine Regel auf jede Datei zu; das muss man mit dem Haken „Gilt für jede Datei“ bestätigen.
- **Begriffe:** „Eines der Wörter“ und „alle Wörter“ trennen den Suchbegriff an Leerraum, Komma und Semikolon. Ein Begriff mit Sonderzeichen (`E-Mail`, `A-123`, `12.05.2026`) muss als Folge im Text stehen. „Genauer Wortlaut“ findet auch Wortteile. Zerlegte Umlaute (Dateinamen vom Mac, manche PDFs) gelten wie normale.
- **Dann:** Tags anhängen und/oder Dokumentart setzen. Die Dokumentart setzen Regeln nur, wo die App den Ort bestimmt: keine Dokumentart und kein freier Ordner gewählt. Die Datei wandert dann in den festen Ordner der Dokumentart, auch wenn sie noch nicht eingeordnet war oder das Konto dahinter gelöscht ist. Wer beim Hochladen selbst einen Ordner oder eine Dokumentart wählt („Speichern unter“), bekommt nur Tags. Mehr als 30 Tags je Eintrag gehen nicht; weitere aus Regeln entfallen.
- **Mail-Anhänge** ziehen mit, wenn eine Regel die Nachricht einordnet, solange sie noch am selben Ort liegen. Bedingungen auf den Absender prüfen bei Anhängen den der Nachricht (eine angehängte Nachricht hat ihren eigenen).
- **Widersprüche:** Wollen Regeln verschiedene Dokumentarten, setzt die App keine und fragt „Welche Regel soll gelten?“: auf der Eintragsseite (Rolle „Schreiben“, mit den Namen der Regeln), gesammelt unter **Ablage** für eigene Uploads und auf der Regelseite für alle mit „Verwalten“. „Keine davon“ lässt die Datei, wo sie ist. Die Frage entfällt auch, wenn jemand selbst eine Dokumentart oder einen Ordner wählt, die Datei verschiebt oder „Ohne Auslesen“ setzt. Wird eine beteiligte Regel geändert oder gelöscht, werden die Dateien neu ausgewertet.
- **Bericht für Admins:** *Verwaltung › Regelkonflikte* fasst offene Fragen geteilter Bereiche nach Bereich und beteiligten Regeln zusammen; eine Antwort gilt für die ganze Gruppe (bis 500 Dateien je Klick) und wird protokolliert. Dateien und Regelnamen stehen nur dort, wo der Admin selbst „Schreiben“ hat, sonst nur Bereich, Anzahl und Dokumentarten. Private Bereiche erscheinen nur als Gesamtzahl.
- **Wann:** nach dem Hochladen im Hintergrund (auch für gelöste Mail-Anhänge), auf der Eintragsseite mit „Regeln erneut anwenden“ (Rolle „Schreiben“) und für den ganzen Bereich mit „Regeln jetzt anwenden“ (Rolle „Verwalten“). Nie bei „Ohne Auslesen“. Wird „Ohne Auslesen“ entfernt, bleibt die Automatik für diese Datei aus (auch das Lösen von Anhängen), bis jemand „Regeln erneut anwenden“ oder „Regeln jetzt anwenden“ drückt. Beim Verschieben in einen anderen Bereich laufen dessen Regeln nicht von selbst. Kurz vor dem Lesen wird „Ohne Auslesen“ noch einmal geprüft; wird der Haken gesetzt, während der Hilfsprozess schon liest, verwirft der Server das Ergebnis. Scheitert das Lesen (Zeitlimit, Lesefehler), wird nicht automatisch wiederholt; Regeln ohne Inhaltsbedingung laufen trotzdem, erneut nur auf Knopfdruck.
- **Testen:** im Formular (auch ohne Name und Aktion) an einem Beispieltext mit Dateiname, Absender und Typ; zeigt jede Bedingung mit ✓/✗. Der Beispieltext wird nicht gespeichert.
- **Regex:** Rust-Syntax der `regex`-Crate (lineare Laufzeit, kein ReDoS; keine Rückverweise und kein Lookaround; `^` und `$` gelten je Zeile), bis 500 Zeichen, übersetzt höchstens 1 MB. Ausdrücke laufen im isolierten Hilfsprozess, je Datei höchstens 3 Sekunden pro Ausdruck und rund 10 Sekunden zusammen. Was länger braucht, zählt als nicht zutreffend und steht im Protokoll; die übrigen Regeln gelten weiter. Würde eine nicht geprüfte Regel eine andere Dokumentart setzen als die zutreffenden, fragt die App nach. Nach drei zu langsamen Dateien hält die App die Regel an; die Regelliste zeigt das, Speichern setzt sie wieder in Gang. Warten Dateien aus mehreren Bereichen, kommen die Bereiche reihum dran.
- **Speicher:** Der Text lebt nur im Speicher des Servers, bis die Regeln ausgewertet sind. Ist die Inhaltssuche an, wird der gespeicherte Text genutzt statt erneut zu lesen.

## Tags

Tags machen Einträge ohne gespeicherten Text auffindbar. Beim Hochladen als Komma-Liste, danach auf der Seite des Eintrags, der Notiz oder der Karte (Rolle „Schreiben“; hinzufügen mit Vorschlägen aus vorhandenen Tags, entfernen mit ×). Regeln: höchstens 30 je Eintrag, je 1 bis 50 Zeichen, kein Komma, keine versteckten Zeichen, `#` vorne fällt weg, Leerraum wird zu einem Leerzeichen, Groß/Klein zählt nicht doppelt. Die **Suche** listet alle Tags aus Bereichen, die man lesen darf, mit Anzahl; ein Klick zeigt die Einträge und grenzt eine weitere Suche auf den Tag ein. Tags sind auch bei „Ohne Auslesen“ erlaubt, weil sie Angaben des Nutzers sind.

## Suche

Die **Suche** findet Dateien, Notizen und Karten aus allen Bereichen, die man lesen darf.

- **Wo gesucht wird:** Titel, Dateiname, Tags, Dokumentart, Ordner, Datum (ohne Datum des Dokuments der Tag der Ablage), Absender und Beschreibung; dazu der Text von Notizen, die Beschreibung und die Kommentare von Karten und der Text von Dateien mit Inhaltssuche. Namen von Boards und Listen und Punkte in Checklisten gehören nicht dazu. Alle Wörter müssen vorkommen, jedes darf woanders stehen (`Strom Rechnung 2025`). Text in Anführungszeichen gilt als genauer Wortlaut.
- **Wortteile:** In den Angaben zählen auch Wortteile („rechnung“ findet „Stromrechnung“), in Texten der Wortanfang. Ein und zwei Zeichen zählen nur als ganzes Wort, Mehrteiliges wie `7.3.2025` oder `E-Mail` beginnt am Wortanfang. Groß/Klein, Akzente und Schreibweise der Umlaute sind egal (`Müller`, `mueller`; `Straße`, `strasse`). Ein Datum geht als `07.03.2025`, `7.3.2025`, `2025-03-07` oder `März 2025`.
- **Reihenfolge:** Treffer im Titel zuerst, dann in Tags, dann der Rest, jeweils zuletzt geänderte zuerst. 25 je Seite, bis 40 Seiten; höchstens 8 Wörter und 200 Zeichen. Fundstellen sind hervorgehoben. Auszüge aus Inhalten gibt es je Seite für bis zu 8 MB Text, danach steht dort nur „Im Inhalt gefunden“. Gleichzeitig laufen höchstens 4 Suchen, je Konto 2; weitere warten bis zu 10 Sekunden.
- **Rechte:** Jede Suche filtert nach den Bereichen des Kontos, auch bei Admins. Ohne Inhaltssuche oder mit „Ohne Auslesen“ findet der Inhalt nie, auch wenn dieselbe Datei an anderer Stelle mit Inhaltssuche liegt; Angaben und Tags zählen weiter. Die Reihenfolge nutzt keine Zahlen aus fremden Bereichen.
- **Speicher:** Der Index (FTS5) liegt in der verschlüsselten DB und wird per Trigger mitgeführt. Er enthält eine zweite, vereinfachte Fassung des Textes. Wird ein Text gelöscht (Inhaltssuche aus, „Ohne Auslesen“, Eintrag gelöscht), verschwindet er sofort auch aus dem Index.
- **Nichts bleibt von selbst:** Suchwörter und Filter stehen nie in der Adresse, also auch nicht im Verlauf des Browsers, in Lesezeichen oder im Protokoll der App oder eines vorgeschalteten Proxys. Die Seite der Treffer hat eine zufällige Kennung (`/suche/treffer/…`), die nur in der eigenen Sitzung gilt. Dauerhaft gespeichert wird nur, was jemand bewusst als Ansicht speichert.
- **Zurück:** Aus einem geöffneten Eintrag führt „Zurück zur Suche“ zu den Treffern, von dort „Zurück zur vorigen Suche“ weiter. Dafür merkt sich der Server die letzten drei Suchen der Sitzung, nur im Arbeitsspeicher und ohne Treffer. Er verwirft sie beim Abmelden, nach 30 Minuten ohne Benutzung, beim Neustart und sobald man eine andere Seite öffnet als Suche, Datei, Notiz oder Karte. Endet die Sitzung auf anderem Weg (Ablauf, von einem anderen Gerät beendet, neues Passwort), sind sie spätestens nach etwa einer Minute weg. Danach zeigt eine alte Adresse „Suche verworfen“. Die Suche beim Verknüpfen einer Karte funktioniert genauso, ohne „Zurück“.

### Ähnliche Inhalte und Einträge (experimentell)

Unter den Treffern stehen bis zu fünf weitere Einträge, die vom Sinn her zur Suche passen, ohne ihre Wörter zu enthalten („Gemüse anbauen“ findet „Tomaten vorziehen“). An Dateien, Notizen und Karten führt „Ähnliche Einträge“ zu verwandten. Beides ist eine Schätzung: Passendes kann fehlen, Unpassendes dabei sein.

- **Wie es geht:** Ein kleines Sprachmodell ([multilingual-e5-small](https://huggingface.co/intfloat/multilingual-e5-small), Lizenz MIT) macht aus Texten Zahlenreihen (Vektoren), die sich vergleichen lassen. Es liegt im Image und rechnet im [Hilfsprozess](#hilfsprozess-für-dateien) auf dem eigenen Server, ohne Netz. Es schreibt keine Texte.
- **Was verglichen wird:** nur Gespeichertes. Von jedem Eintrag Titel, Dateiname, Tags, Dokumentart, Absender und Beschreibung, dazu der Text von Notizen, die Beschreibung und die Kommentare von Karten und der Text von Dateien mit Inhaltssuche. Bei „Ohne Auslesen“ zählen allein die Angaben. Aus einem Text, der nach dem Hochladen verworfen wird, bleibt auch kein Vektor. Lange Texte zerlegt die App in Abschnitte von etwa 900 Zeichen und vergleicht die ersten 100.
- **Rechte:** wie bei der Suche, auch die Filter gelten. Ob dieselbe Datei woanders mit Inhaltssuche liegt, spielt keine Rolle.
- **Speicher:** Die Vektoren liegen in der verschlüsselten DB, 384 Byte je Abschnitt, und damit auch im Backup. Aus ihnen lässt sich grob ablesen, wovon ein Text handelt; sie sind geschützt wie der Text selbst. Ändert oder löscht jemand den Text, verschwinden sie sofort. Suchanfragen und ihre Vektoren speichert die App nicht.
- **Rechenzeit:** Neues liest die App im Hintergrund ein, meist innerhalb von Sekunden, mit höchstens der halben Zeit eines Prozessorkerns. Ein kurzer Eintrag braucht etwa 0,1 Sekunden, ein voller Abschnitt etwa eine. Nach dem Update sind alle vorhandenen Einträge dran, das kann Stunden dauern. Der Hilfsprozess belegt dabei rund 200 MB Arbeitsspeicher und endet, wenn ihn 5 Minuten niemand braucht.
- **Ausschalten:** Verwaltung → Einstellungen, für alle Konten. Dabei werden alle Vektoren gelöscht; nach dem Einschalten berechnet die App sie neu.

### Filter und Ansichten

- **Filter** (unter „Filter“ aufklappen): Art (Notiz, Karte, Datei oder ein Dateityp wie PDF, Bild, Outlook-Nachricht), Dokumentart, Bereich, „Angelegt von“, Tag und Datum von/bis (einschließlich; Datum des Dokuments, sonst der Tag der Ablage in UTC). Alle gesetzten Filter müssen zutreffen, sie gehen auch ohne Suchwort. Jeder gesetzte Filter steht über den Treffern und lässt sich dort mit × aufheben.
- **Rechte:** Filter grenzen nur ein. Zur Auswahl stehen nur eigene Bereiche und Personen, die darin etwas angelegt haben. Ein Bereich ohne Leserecht verhält sich wie einer, den es nicht gibt („nicht verfügbar“, keine Treffer).
- **Ansichten:** „Diese Suche als Ansicht speichern“ merkt sich Suchwörter und Filter unter einem Namen (bis 64 Zeichen, höchstens 50 je Konto). Sie stehen auf der leeren Suchseite unter „Meine Ansichten“. Derselbe Name ersetzt die alte Ansicht. Ansichten sieht nur das eigene Konto; gespeichert ist die Suche, nicht das Ergebnis, Rechte gelten also bei jedem Öffnen neu.

## Notizen

Im **Arbeitsbereich** stehen die zuletzt geänderten Notizen aus allen Bereichen, die man lesen darf. „Neue Notiz“ legt eine Notiz in einem Bereich mit Recht „Schreiben“ an; Titel bis 200 Zeichen, Text in Markdown bis 200 000 Zeichen. „Vorschau“ zeigt das Ergebnis, ohne zu speichern (der Server rendert, kein JavaScript nötig). Lesen mit Rolle „Lesen“, Bearbeiten und Löschen mit „Schreiben“ im Bereich der Notiz.

- **Versionen:** Jedes Speichern mit geändertem Titel oder Text legt eine Version an (wer, wann, ganzer Text). Der **Verlauf** zeigt sie, jede mit der Änderung gegenüber der Version davor oder dem Unterschied zur aktuellen. „Zurücksetzen“ (Rolle „Schreiben“) macht eine alte Version wieder aktuell und legt dafür eine neue an.
- **Gleichzeitig bearbeitet:** Hat inzwischen jemand anderes gespeichert, wird nichts überschrieben. Die Seite zeigt den Unterschied und behält den eigenen Text im Feld; erst ein zweites Speichern übernimmt ihn.
- **Was im Verlauf bleibt:** die neuesten 200 Versionen je Notiz, ältere fallen beim Speichern weg. Wer die Notiz lesen darf, sieht auch den Verlauf. **Etwas Vertrauliches, das aus dem Text gelöscht wurde, steht also weiter in alten Versionen**; dafür gibt es das Löschen einzelner Versionen (nächster Punkt). Die Suche findet nur den aktuellen Text. Notizen von vor dem Update beginnen mit ihrem damaligen Stand als Version 1.
- **Einzelne Versionen löschen:** auf der Seite einer alten Version, mit Häkchen (Rolle „Schreiben“, wie beim Löschen der ganzen Notiz). Das lässt sich nicht rückgängig machen; im Verlauf fehlt danach die Nummer, im Protokoll steht, wer sie gelöscht hat (ohne Titel und Text). Die aktuelle Version lässt sich so nicht löschen. Jede Version enthält den ganzen Text, Vertrauliches kann also in mehreren stehen. In Backups, die vorher entstanden sind (auch den automatischen unter `/data/db/backups/`), bleibt die Version enthalten.
- **Schutz gegen eingeschleusten Code:** Markdown wird mit `pulldown-cmark` zerlegt und nur über eine feste Erlaubnisliste zu HTML: Überschriften, Absätze, Listen, Aufgaben (als ☑/☐), Zitate, Code, Tabellen, Hervorhebung, Links. Rohes HTML aus der Notiz erscheint als Text. Links nur mit `http`, `https`, `mailto` oder relativ; Adressen mit Leer- oder Steuerzeichen fallen weg (der Text bleibt). Bilder werden zu Links, damit nichts von außen nachgeladen wird. Keine `style`-, `class`- oder `id`-Attribute. Die Ausgabe steht in einem Bereich mit `hx-disable`; dazu gilt die strenge CSP. Wiki-Links, Bilder aus der Ablage und der Editor folgen.

## Boards

Boards stehen im **Arbeitsbereich** über den Notizen und auf der Seite ihres Bereichs. Ein Board gehört zu einem Bereich: Wer dort „Lesen“ darf, sieht es mit allen Karten; „Schreiben“ erlaubt alles andere, auch das Löschen. Boards und Karten bleiben in ihrem Bereich, Karten auf ihrem Board.

- **Listen und Karten:** Karten und Listen lassen sich mit der Maus ziehen, auf Touch-Geräten nach kurzem Halten. Dasselbe geht ohne Ziehen und ohne JavaScript: auf der Seite der Karte unter „Verschieben“, bei Listen unter „Liste bearbeiten“. Passt ein Zug nicht mehr zum neuen Stand, lehnt der Server ihn mit einer Meldung ab.
- **Karte:** Pflicht ist nur der Titel (bis 200 Zeichen). Dazu Beschreibung in Markdown (bis 20 000 Zeichen, gleiche Erlaubnisliste wie bei Notizen), Termin, Zuständige, Checkliste, Tags und „erledigt“. Überfällig ist eine offene Karte ab dem Tag nach dem Termin (UTC).
- **Gleichzeitig bearbeiten:** Hat inzwischen jemand Titel oder Beschreibung geändert, wird nichts überschrieben; der eigene Text bleibt im Formular. Einen Verlauf wie bei Notizen gibt es für Karten nicht.
- **Kommentare:** in Markdown (bis 5000 Zeichen), schreiben mit „Schreiben“. Ändern kann einen Kommentar nur, wer ihn geschrieben hat; löschen auch, wer den Bereich verwaltet. Wird ein Konto gelöscht, bleiben seine Kommentare ohne Namen stehen.
- **Verknüpfungen:** Unter „Notizen und Dateien“ auf der Karte lassen sich Notizen und Dateien suchen (wie in der Suche, ohne Suchwort stehen dort die zuletzt geänderten) und verknüpfen, auch aus anderen Bereichen. Das braucht „Schreiben“ an der Karte und „Lesen“ am Ziel; lösen ebenso. Notizen und Dateien zeigen unter „Verwendet in“ ihre Karten. Rechte entstehen dadurch nicht: Wer nur eine Seite lesen darf, sieht von der anderen nichts, auch nicht in der Zahl auf dem Board. Liegt das Ziel in einem anderen Bereich als die Karte, meldet eine offene Karte Änderungen daran nicht; zu sehen sind sie nach dem Neuladen. Wird eine Seite gelöscht, verschwindet nur die Verknüpfung.
- **Live:** Ein offenes Board zeigt Änderungen anderer sofort, angefangener Text und aufgeklappte Listen bleiben dabei. Offene Karten und Notizen melden, dass sich etwas geändert hat, und bieten das Neuladen an. Hat dort jemand das Formular zum Bearbeiten offen, steht der Name für alle mit Zugriff auf den Bereich dabei; gespeichert wird das nicht. Dafür hält jede sichtbare Seite eine Anfrage offen, höchstens 8 je Konto und zusammen höchstens die Hälfte von `KB_MAX_CONNECTIONS`. Darüber hinaus und ohne JavaScript geht alles wie sonst, nur mit Neuladen. Darüber laufen nie Inhalte, nur ein Zähler und Namen. Eine offene Seite verlängert die Sitzung nicht; endet Sitzung oder Zugriff, endet auch die Verbindung.
- **Zuständige:** nur Personen mit Zugriff auf den Bereich. Wer den Bereich verlässt, ist dort für nichts mehr zuständig. Benachrichtigungen gibt es nicht.
- **Löschen** ist endgültig. Eine Liste geht mit ihren Karten, aber nur, wenn darin noch dieselben liegen wie beim Bestätigen; ein Board geht mit allem darin. Im Protokoll steht, wer gelöscht hat, ohne Titel und Text.
- **Grenzen:** 200 Boards je Bereich, 30 Listen und 2000 Karten je Board, 100 Punkte je Checkliste, 200 Kommentare und 50 Verknüpfungen je Karte (es zählen die, die man selbst sieht); „Verwendet in“ zeigt höchstens 100 Karten.

## Oberfläche

- **Kontomenü** (oben rechts, unter dem eigenen Namen): Konto, Verwaltung (nur Admins), Darstellung, Abmelden.
- **Darstellung:** „automatisch“ folgt dem System, sonst fest hell oder dunkel. Die Wahl merkt sich nur dieser Browser. Gedruckt wird immer hell.
- **Suchkatze:** wühlt in den Akten, solange eine Suche läuft. „Suchkatze: an/aus“ im Kontomenü merkt sich nur dieser Browser. Wer im System weniger Bewegung eingestellt hat, sieht sie still sitzen.
- **Browser:** gebraucht wird eine Version ab Mitte 2024 (Chrome/Edge 123, Firefox 121, Safari 17.5); ältere zeigen die Farben nicht richtig.
- **Für Änderungen am Aussehen:** Farben, Abstände und Schriftgrößen stehen als Werte am Anfang von `crates/kb-server/assets/app.css`, jede Farbe einmal mit hellem und dunklem Wert. Text hat mindestens 4,5:1 Kontrast, der Rand von Feldern und Knöpfen mindestens 3:1.

## Ansicht von PDF und JSON

PDF- und JSON-Dateien lassen sich direkt auf der Eintragsseite ansehen. Die Datei kommt über denselben Download wie „Herunterladen“, mit derselben Rechteprüfung; angezeigt wird sie nur im Browser, der Server wertet dafür nichts aus.

- **PDF:** mit pdf.js 6.5.438, fest eingebaut und per Prüfsumme gesichert (`assets/vendor/README.md`). Jede Seite wird als Bild gezeichnet, erst wenn sie in Sicht kommt. Es gibt keine Text- und keine Link-Ebene, keine Formulare und keine Skripte aus dem PDF; Links im PDF sind nicht anklickbar. WebAssembly bleibt aus (die CSP erlaubt es nicht), Bilder in JPEG 2000 und JBIG2 dekodiert pdf.js dann in JavaScript. PDFs mit Passwort werden nicht angezeigt. Bis 64 MB.
- **JSON:** als aufklappbarer Baum; Unterebenen werden erst beim Aufklappen gebaut, lange Listen in Schritten zu 500. Werte erscheinen nur als Text, nie als HTML. Bis 4 MB; bei JSON ersetzt der Baum den Textauszug.
- Größere Dateien zeigen nur einen Hinweis; Herunterladen geht immer.

## Dateiablage

Hochgeladene Dateien liegen unter `/data/blobs/`, jede einzeln verschlüsselt (XChaCha20-Poly1305 in Blöcken zu 64 KiB). Die Dateinamen sind ein HMAC der Prüfsumme, man sieht ihnen also nicht an, welche Datei darin steckt. Gleiche Dateien liegen nur einmal da, auch wenn sie in mehreren Bereichen eingetragen sind. Hinweise auf Doppelte bekommt man aber nur für Bereiche, die man selbst lesen darf.

- Ordner `0700`, Dateien `0600`. Klartext landet nie auf der Platte; laufende Uploads liegen verschlüsselt in `/data/blobs/tmp/` und werden beim Start weggeräumt.
- Beim Lesen werden Größe und SHA-256 gegen die DB geprüft; eine veränderte, gekürzte oder vertauschte Datei wird abgelehnt.
- Dateien ohne Eintrag (nach Löschen von Einträgen, Bereichen oder Konten) räumt die App selbst weg, beim Start gleicht sie Ablage und DB ab.
- **Backup:** siehe „Backup“. Von Hand kopiert gehören `/data/db/` und `/data/blobs/` zusammen (App vorher anhalten) und sind nur mit demselben Schlüssel (Schlüsseldatei oder Passphrase) lesbar.

### Kontingent je Konto

Damit niemand allein den Platz für alle verbraucht, hat jedes Konto eine Grenze: 10 GB und 20 000 Einträge. Admins ändern beides für alle Konten zusammen unter **Verwaltung › Einstellungen › Speicher je Konto**, das gilt sofort. Ist dort ein Feld leer, gilt die Vorgabe aus `KB_QUOTA_GB` oder `KB_QUOTA_ENTRIES` (Änderung nach einem Neustart). Eine kleinere Grenze löscht nichts. Den eigenen Stand zeigt die Seite **Konto**.

- Gezählt wird, was ein Konto angelegt hat, auch in geteilten Bereichen: Dateien (auch gelöste Mail-Anhänge), jede gespeicherte Fassung einer Notiz und Karten auf Boards. Bei Karten zählt die Beschreibung bei der Person, die sie zuletzt gespeichert hat, ein Punkt der Checkliste und ein Kommentar bei der, die ihn angelegt hat. Gleiche Dateien zählen bei jedem Eintrag voll, obwohl sie nur einmal gespeichert sind; sonst verriete der Verbrauch, ob es eine Datei anderswo schon gibt. Bereiche, in denen das Konto nicht mehr schreiben darf, zählen nicht mit.
- Wer die Grenze erreicht, kann weiter lesen, herunterladen und löschen, aber nichts Neues ablegen. Passen die Anhänge einer Mail nicht alle hinein, legt die App keinen davon ab; die Mail selbst bleibt vollständig. Fehlende Anhänge holt sie nach, sobald wieder Platz ist (siehe „Lesemodi und Text aus Dateien“).
- Unabhängig davon nimmt die App nichts mehr an, wenn auf dem Datenträger weniger als 256 MB frei sind. So laufen Datenbank und Anmeldung weiter. Vorschaubilder, gelesene Texte und Backups zählen nicht zum Kontingent; für den Datenträger also mehr einplanen als die Summe der Konten.

## Profilbilder und Logo

PNG, JPG und WebP bis 10 MB, erkannt am Inhalt, nicht am Dateinamen; SVG und andere Formate werden abgelehnt. Jedes Bild wird im isolierten Hilfsprozess vollständig dekodiert, nach der EXIF-Ausrichtung gedreht und als neues PNG gespeichert, dabei gehen alle Metadaten (z. B. GPS, Kamera) verloren. Profilbilder werden quadratisch auf 256 × 256 gebracht: entweder mittig zugeschnitten oder, mit dem Häkchen „Ausschnitt selbst wählen“, nach einem im Browser gewählten Ausschnitt (verschieben per Maus, Finger oder Pfeiltasten, Zoom per Regler, Mausrad oder +/−). Geschickt werden dabei nur Position und Größe des Ausschnitts sowie die Bildgröße, wie der Browser sie gesehen hat. Der Hilfsprozess passt den Ausschnitt ins Bild ein und lehnt ihn mit einer eigenen Meldung ab, wenn der Browser das Bild anders sieht (etwa weil er die Drehung aus den Metadaten nicht beachtet). Das Logo wird auf höchstens 512 × 512 verkleinert. Gespeichert wird nur das neue PNG, in der verschlüsselten DB. Das Logo ist ohne Anmeldung abrufbar (`/logo`), weil es auf der Anmeldeseite und im Browser-Tab erscheint; Profilbilder nur mit Anmeldung.

## Tresor-Modus (Passphrase)

Mit `KB_KEY_MODE=passphrase` gibt es keine Schlüsseldatei. Die Passphrase (mindestens 20 Zeichen) wird im Assistenten gesetzt; daraus leitet die App mit Argon2id (256 MiB, 2 Durchläufe) den Hauptschlüssel ab. Gespeichert wird nur Salz und Parameter in `/data/db/vault`, die Passphrase nie.

- Nach **jedem Neustart** ist die App gesperrt, bis jemand unter `/entsperren` die Passphrase eingibt. Bis dahin ist nur diese Seite erreichbar; der Healthcheck meldet „gesperrt“ und bleibt gesund.
- Schützt zusätzlich gegen eine gestohlene Festplatte samt Docker-Secrets, kostet aber den automatischen Start.
- **Passphrase verloren = Daten verloren.** `/data/db/vault` gehört zur Sicherung, ist ohne Passphrase aber wertlos.
- Fehlversuche beim Entsperren bremsen wie bei der Anmeldung: streng je Adresse, dazu nach 100 Fehlversuchen für alle zusammen, dann höchstens 1 Minute am Stück. Eine einzelne Adresse kann das Entsperren so nicht verhindern. Bekannte Grenze: Viele Adressen zusammen können es verzögern, ebenso ein Rechner im selben IPv6-Netz mit ständig wechselnden Adressen; dann ihre Netze aussperren oder kurz vom Netz trennen und neu starten.
- Nach einem Update kann das Entsperren länger dauern, weil die Datenbank umgestellt wird. Nach 20 Sekunden sagt die Seite das; es läuft im Hintergrund weiter.
- Den Modus wechseln geht nur vor der Einrichtung.
- `compose.yaml` erwartet die Datei `secrets/kb_master_key` trotzdem. Statt eines Schlüssels genügt eine leere Datei: `install -d -m 0700 secrets && touch secrets/kb_master_key`. Dazu `KB_KEY_MODE=passphrase` in `.env`.

## Netz: wer darf rein

Die App prüft **selbst** jede Verbindung, unabhängig von Firewall und Docker:

1. **Erlaubte Netze:** fest `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `::1`, `fc00::/7`. Nur erweiterbar, nie abschaltbar. Liegt das VPN in einem anderen Bereich (z. B. Tailscale `100.64.0.0/10`), wird es in `KB_ALLOWED_NETWORKS` ergänzt. Verbindungen aus anderen Netzen werden direkt nach dem Verbindungsaufbau getrennt, ohne HTTP-Antwort.
2. **Erlaubte Hostnamen:** Anfragen mit fremdem `Host` werden abgewiesen (Schutz gegen DNS-Rebinding). Wer die App per Name aufruft (z. B. `kb.home.arpa`), trägt den Namen in `KB_TRUSTED_HOSTS` ein.
3. **Reverse Proxy:** `X-Forwarded-For` wird nur ausgewertet, wenn die Gegenstelle in `KB_TRUSTED_PROXIES` steht, und von rechts gelesen. Fehlt der Header, wird die Anfrage abgelehnt.
4. **Standard-Gateway gesperrt:** Bei Portweiterleitungen, die die echte Quelladresse nicht erhalten, sieht die App jeden Client, auch aus dem Internet, mit der Gateway-Adresse des Docker-Netzes. Das betrifft laut Docker-Doku Rootless-Docker mit dem Standard-Porttreiber und den `docker-proxy` (z. B. Aufrufe vom Docker-Host über `localhost`). Deshalb sperrt die App ihr Standard-Gateway. Freigabe mit `KB_TRUST_GATEWAY=true` nur, wenn sicher ist, dass von außen keine Verbindung über diesen Weg kommt.

**Wichtig:** Veröffentlichte Docker-Ports umgehen `ufw`. Die Compose-Vorlage verlangt deshalb `KB_BIND_ADDRESS` ausdrücklich (LAN-Adresse des Hosts), nie `0.0.0.0`, wenn der Host am Internet hängt. Vom Docker-Host selbst die LAN-Adresse aufrufen, nicht `localhost` (das liefe über `docker-proxy` und wird abgewiesen, siehe Punkt 4).

**Verbindungen:** Eine Adresse bekommt höchstens ein Viertel von `KB_MAX_CONNECTIONS`, mindestens aber 8; ein IPv6-Netz (`/64`) zusammen doppelt so viele. Weitere werden getrennt und im Log gemeldet, höchstens einmal je Minute mit ihrer Zahl. Für Proxys aus `KB_TRUSTED_PROXIES` gilt nur die Gesamtzahl. Teilen sich alle Clients eine Adresse (`KB_TRUST_GATEWAY=true`, NAT vor dem VPN), teilen sie sich auch dieses Viertel; bei Bedarf `KB_MAX_CONNECTIONS` erhöhen. Nach 2 Minuten ohne Anfrage schließt die App eine Verbindung, der Browser baut sie bei Bedarf neu auf. Nimmt ein Client 90 Sekunden lang nichts ab, obwohl eine Antwort bereitliegt, wird die Verbindung getrennt. Läuft darauf noch etwas anderes, etwa ein Upload, wartet die App dessen Ende ab.

Zusätzliche Netze in `KB_ALLOWED_NETWORKS` müssen mindestens `/8` (IPv4) bzw. `/32` (IPv6) groß sein; öffentliche Bereiche werden beim Start als Warnung geloggt.

## Netz: kein Weg nach draußen

Die App enthält keinen Netzwerk-Client. Zusätzlich verhindert die Umgebung Verbindungen nach außen.

**Direkter Betrieb (Standard in `compose.yaml`):** eigenes Bridge-Netz `kb0` ohne NAT (`enable_ip_masquerade=false`). Veröffentlichte Ports funktionieren, aber Pakete aus dem Container gehen mit ihrer internen Adresse raus und bekommen aus dem Internet keine Antwort.

**Streng (empfohlen bei Hosts mit Internet-Anschluss):** zusätzlich auf dem Host neue Verbindungen *aus* dem Container verwerfen. Antworten auf eingehende Verbindungen bleiben erlaubt:

```sh
iptables -I DOCKER-USER -i kb0 -m conntrack --ctstate NEW -j DROP
```

Die Regel gilt bis zum Neustart des Servers. Dauerhaft z. B. mit einem systemd-Dienst, der sie nach `docker.service` setzt.

**Hinter Reverse Proxy:** App nur in einem `internal: true`-Netz, der Proxy hängt in diesem und im normalen Netz. Interne Netze haben keine Route nach außen; Ports lassen sich dort aber nicht veröffentlichen, daher nur mit Proxy nutzbar. Proxy-Adresse in `KB_TRUSTED_PROXIES` eintragen. Fertiges Beispiel: [Installation](installation.md#hinter-einem-reverse-proxy).

### Test (17.12.2026 mit Docker 29.9, wiederholt am 23.12.2026 mit 29.10)

In einer Testumgebung mit simuliertem Heimnetz-Client (`192.168.77.2`) und Internet-Host (`203.0.113.2`) per Netz-Namespaces:

| Prüfung | Ergebnis |
| --- | --- |
| Heimnetz-Client → App | 200, echte Quelladresse im Log |
| Internet-Client → App | Verbindung getrennt, Log „nicht erlaubtes Netz“ |
| Container im Netz `kb0` (ohne NAT) → Internet-Host | keine Verbindung (Timeout) |
| zum Vergleich Container in Standard-Bridge (mit NAT) → Internet-Host | 200 |
| mit `DOCKER-USER`-Regel → Internet-Host | keine Verbindung (Timeout) |
| mit `DOCKER-USER`-Regel: Heimnetz-Client → App | 200 |
| Container im `internal`-Netz hinter Caddy → Internet-Host | keine Verbindung |
| Internet-Client über Caddy, auch mit gefälschtem `X-Forwarded-For` | 403, echte Adresse im Log |
| `internal`-Netz: veröffentlichter Port | wird von Docker ignoriert (bestätigt) |
| Container läuft als `10001:10001`, read-only, ohne Capabilities, `no-new-privileges`, Healthcheck | bestätigt |

## HTTPS

- **Standard:** Die App spricht selbst HTTPS, nur TLS 1.3 (Mozilla-Profil „Modern“), mit hybridem Post-Quanten-Schlüsseltausch (X25519MLKEM768), HTTP/2 und HSTS. Unverschlüsseltes HTTP auf dem Port wird nicht beantwortet.
- Beim ersten Start erzeugt sie ein **selbst signiertes Zertifikat** (ECDSA P-256, 397 Tage, Erneuerung 30 Tage vor Ablauf) unter `/data/tls/`. Der SHA-256-Fingerabdruck steht im Log (`docker compose logs | grep Fingerabdruck`). Beim ersten Aufruf warnt der Browser; dann den Fingerabdruck im Zertifikatsdialog mit dem Log vergleichen. Eingetragene `KB_TRUSTED_HOSTS` landen im Zertifikat. Neu erzeugen: `/data/tls/` löschen und neu starten. Ob es bald abläuft, prüft die App beim Start und danach täglich. Ein erneuertes Zertifikat gilt sofort, ohne Neustart; der neue Fingerabdruck steht im Log, und der Browser warnt einmal.
- **Eigenes Zertifikat** (z. B. von einer eigenen CA): `KB_TLS=files` mit `KB_TLS_CERT_FILE` und `KB_TLS_KEY_FILE`, den Pfaden **im Container**. Der private Schlüssel darf nur für den Benutzer `10001` lesbar sein, sonst startet die App nicht (`sudo chown 10001:10001 secrets/tls.key && sudo chmod 0400 secrets/tls.key`); das Zertifikat muss er lesen können. Beide einbinden, z. B. mit einer `compose.override.yaml` neben `compose.yaml`:

  ```yaml
  services:
    knowledgebase:
      volumes:
        - ./secrets/tls.crt:/run/tls/tls.crt:ro
        - ./secrets/tls.key:/run/tls/tls.key:ro
  ```

  Dazu in `.env`: `KB_TLS_CERT_FILE=/run/tls/tls.crt` und `KB_TLS_KEY_FILE=/run/tls/tls.key`.
- **Hinter Reverse Proxy:** `KB_TLS=off` ist nur zusammen mit `KB_TRUSTED_PROXIES` erlaubt. Dann nimmt die App direkte Verbindungen nur noch vom Proxy (und von sich selbst für den Healthcheck) an, damit nie Klartext durchs Heimnetz geht.

## Versionen und Releases

Die Version steht in `Cargo.toml` und unten auf jeder Seite. Vorabversionen heißen `0.1.0-alpha.1` oder `0.1.0-beta.1`, danach folgt `0.1.0`.

**Release machen**

1. Die Basis-Images im `Dockerfile` auf neue Fassungen prüfen und die Digests anheben. Dafür kommen keine automatischen PRs; Dependabot meldet nur Sicherheits-Updates für Rust-Bibliotheken und GitHub-Actions.
2. In einem PR die Version in `Cargo.toml` erhöhen, einmal `cargo build` laufen lassen (zieht `Cargo.lock` nach) und in `CHANGELOG.md` einen Abschnitt `## <Version>` schreiben.
3. Nach dem Merge auf GitHub: **Actions → Release → Run workflow**, Branch `main`.

Der Ablauf prüft alles wie die CI, lädt genau das geprüfte Image hoch, signiert es und legt Git-Tag `v<Version>` und Release an. Am Release hängen die Stückliste (SBOM, CycloneDX) der Rust-Bibliotheken und die Liste der Debian-Pakete im Image. Eine Version, die es schon gibt, oder eine ohne Abschnitt in `CHANGELOG.md` lehnt er ab. Bricht nur das Veröffentlichen ab, reicht „Re-run failed jobs“ (bis 30 Tage danach).

**Image-Tags** (`ghcr.io/kaerichris/katzalog`, nur für amd64)

| Tag | Bedeutung |
| --- | --- |
| Versionsnummer, z. B. `0.1.0` | genau diese Version; empfohlen |
| `alpha`, `beta` | neueste Vorabversion dieser Art |
| `latest` | neueste fertige Version, ab `0.1.0` |

Die Versionen bis `0.1.0-beta.3` liegen weiter unter dem früheren Namen `ghcr.io/kaerichris/pupiknows`, neue kommen dort nicht mehr dazu ([Umstieg](installation.md#von-knowledgebase-zu-katzalog)).

Installieren, aktualisieren und zurückgehen: [`installation.md`](installation.md). Debian-Updates kommen erst mit dem nächsten Release ins Image. Die Prüfsumme aus dem Release sichert den Inhalt.

**Signatur:** Ab `0.1.0-beta.2` signiert der Release-Ablauf jedes Image. Sie belegt, dass genau dieses Image im Ablauf `release.yml` dieses Repositorys auf `main` entstanden ist. Einen eigenen Schlüssel dafür gibt es nicht: GitHub weist sich bei [Sigstore](https://www.sigstore.dev/) aus, und dort steht die Signatur in einem öffentlichen Verzeichnis. Prüfen geht auf jedem Rechner mit der [GitHub CLI](https://cli.github.com/), angemeldet mit einem beliebigen Konto und mit der Prüfsumme aus dem Release:

```sh
gh attestation verify "oci://ghcr.io/kaerichris/katzalog@sha256:…" \
  --repo KaeriChris/katzalog \
  --signer-workflow KaeriChris/katzalog/.github/workflows/release.yml \
  --source-ref refs/heads/main
```

`0.1.0-beta.2` und `0.1.0-beta.3` sind unter dem früheren Namen des Repositorys signiert, und der steht fest in der Signatur. Bei ihnen in allen drei Angaben `pupiknows` statt `katzalog` einsetzen. Für neuere Versionen gilt nur der neue Name.

Die App selbst prüft die Signatur nicht, und ohne Prüfung läuft alles wie bisher.

## Schlüssel und Datenbank

- Die Datenbank liegt verschlüsselt (SQLCipher 4, AES-256 mit HMAC-SHA512 pro Seite) unter `/data/db/knowledgebase.db`. Der Schlüssel dafür wird per HKDF-SHA256 aus dem Hauptschlüssel abgeleitet; die Dateiablage nutzt eigene, getrennt abgeleitete Schlüssel.
- Der Hauptschlüssel kommt als Docker-Secret (`secrets/kb_master_key`, mindestens 32 Zeichen). Die App startet nicht, wenn die Datei für Gruppe oder andere lesbar ist. Compose bindet die Datei mit den Rechten vom Host ein, deshalb gehört sie dem Benutzer `10001` mit Rechten `0400`.
- **Ohne Hauptschlüssel sind Datenbank und Backups verloren.** Den Schlüssel getrennt von den Backups sichern (z. B. im Passwort-Manager).
- Vor jeder Datenbank-Migration (also bei Updates) legt die App automatisch ein verschlüsseltes Backup unter `/data/db/backups/` an; die letzten 5 bleiben erhalten. Ein Downgrade auf eine ältere Version verweigert die App.
- Alle Dateien und Ordner unter `/data/db` sind nur für die App lesbar (`0600`/`0700`).

## Backup

Unter **Verwaltung → Backup** (nur Admins):

- **Backup erstellen** schreibt die ganze Datenbank und alle Dateien in **eine** Datei `/data/backups/knowledgebase-JJJJMMTT-HHMMSS.kbb` (Zeit in UTC). Die App läuft weiter. Das Backup hat einen festen Stand: Was währenddessen dazukommt, fehlt darin; was gelöscht wird, ist noch drin. Danach wird es vollständig geprüft und erst dann in die Liste gelegt.
- **Prüfen** liest ein Backup noch einmal ganz: Prüfsumme über alles, jede Seite der Datenbank, jede Datei entschlüsselt und mit der Datenbank verglichen. Waren Dateien schon beim Sichern beschädigt oder weg, nennt die App die Anzahl; das Backup bleibt brauchbar. So ein Backup trägt `-mit-luecken` im Namen. Ist die Backup-Datei selbst beschädigt, heißt sie nach dem Prüfen `-unbrauchbar` und lässt sich nicht einspielen.
- **Herunterladen** und woanders aufbewahren. Backups auf demselben Volume helfen nicht, wenn die Platte ausfällt.
- Es läuft immer nur ein Auftrag. Nach einem neuen, heilen Backup bleiben insgesamt **5**: Zuerst löscht die App unbrauchbare, dann die mit Lücken, dann die ältesten. Hat das neue selbst Lücken (siehe „Prüfen“), löscht sie nichts, denn ältere enthalten vielleicht noch heile Fassungen. Zeitgesteuert gibt es sie noch nicht.
- **Platz:** Jedes Backup ist etwa so groß wie Datenbank und Dateien zusammen. Reicht der Platz nicht (256 MB müssen für den Betrieb frei bleiben), beginnt es nicht.

**Was drin ist:** Datenbank (Konten, Bereiche, Einträge, Notizen, Boards, Suchindex, Vektoren, Einstellungen, Logo), alle Dateien und im Tresor-Modus die Tresor-Datei (Salz). **Nicht drin:** der Hauptschlüssel, `secrets/`, `.env`, das TLS-Zertifikat und die zusätzlichen Netze und Hostnamen aus `/data/settings/access`. Diese gesondert sichern oder nach dem Einspielen neu eintragen.

**Schutz:** Alles darin ist verschlüsselt wie auf dem Server. Wer die Datei hat, sieht ohne Schlüssel nur Zeitpunkt, Anzahl und Größe der Dateien. Jede Änderung an der Datei fällt auf. Im Tresor-Modus schützt allein die Passphrase: Wer das Backup hat, kann Passphrasen in Ruhe durchprobieren, also eine lange wählen. Endgültig Gelöschtes bleibt in älteren Backups enthalten.

**Schlüssel getrennt aufbewahren.** Ein Backup ohne den Schlüssel (oder die Passphrase), der beim Erstellen galt, ist wertlos.

Einspielen, auch auf einem neuen Server: [`installation.md`](installation.md#backup-einspielen).

## Hilfsprozess für Dateien

Hochgeladene Dateien liest nie der Server selbst, sondern pro Datei ein kurzlebiger Prozess `kb-extract`. Er bekommt die Datei über eine Pipe, keine Umgebungsvariablen und sperrt sich vor dem Lesen selbst ein:

- **Limits:** 1 GiB Adressraum, 20 s CPU, keine Dateien schreiben, keine Kindprozesse, kein Core-Dump; dazu 30 s Wanduhr-Limit und 16 MiB Ausgabe-Limit vom Server.
- **Speicher knapp:** Der Hilfsprozess meldet sich beim Kernel als erster zum Beenden (`oom_score_adj`). Stößt der Container an `mem_limit` (2 GB), trifft es ihn und nicht die App; die Datei wird später erneut versucht.
- **Landlock:** kein Dateisystem- und kein Netzzugriff, keine Signale nach außen.
- **Seccomp:** nur eine Handvoll Systemaufrufe (stdin lesen, stdout/stderr schreiben, Speicher ohne Ausführrechte, beenden). Alles andere beendet den Prozess sofort.

Für „Ähnliche Inhalte“ läuft derselbe Hilfsprozess mit dem Sprachmodell. Er liest zuerst das Modell aus dem Image und sperrt sich dann genauso ein, bevor er den ersten Text bekommt. Er bleibt für mehrere Texte bestehen, hat deshalb 30 Minuten CPU-Zeit und startet danach neu; für jeden Text gilt ein Limit von 20 s.

Beim Start prüft der Server, dass die Sandbox wirklich greift (der Hilfsprozess versucht absichtlich eine Datei zu öffnen und muss dabei beendet werden). Schlägt das fehl, startet der Server nicht. Im Log: `Hilfsprozess-Sandbox geprüft … landlock=full seccomp=on`. Mit Docker 29 und dem Standard-Seccomp-Profil getestet.

## Container-Härtung

Siehe `compose.yaml`: ohne root, schreibgeschütztes Dateisystem (nur `/data` und ein kleines `/tmp` mit `noexec`), alle Capabilities entfernt, `no-new-privileges`, Limits für Speicher, CPU, Prozesse und Dateien, Log-Rotation. Das Image enthält nur die beiden Programme und das Sprachmodell auf `debian:13.8-slim` (per Digest fixiert) und keine Werkzeuge wie `curl`. Rootless-Docker ist möglich, braucht aber wegen der Quelladressen den Porttreiber `slirp4netns` oder einen Reverse Proxy (siehe oben).
