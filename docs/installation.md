# Installation, Update und Backup

Schritt für Schritt vom leeren Server bis zum geprobten Backup. Was die App im Einzelnen tut und alle Einstellungen: [`betrieb.md`](betrieb.md).

## Voraussetzungen

- Linux auf **amd64**, empfohlen Debian 13. Der Kernel braucht Landlock und Seccomp (bei Debian 13 vorhanden); ohne wirksame Seccomp-Sperre startet die App nicht.
- **Docker** mit Compose ab 2.24.4: entweder `sudo apt install docker.io docker-compose` oder die Docker Engine aus dem Docker-Repository. Die Befehle unten braucht ein Konto, das Docker benutzen darf (Gruppe `docker`, gleichbedeutend mit Root-Rechten); sonst `sudo` davor setzen.
- **Speicher:** bis 2 GB RAM für den Container. Platz für die Dateien, dazu je Backup noch einmal so viel (höchstens 5 bleiben liegen).
- Eine **feste Adresse** des Servers im eigenen Netz, im Folgenden `192.168.1.10`.
- Browser ab Mitte 2024 (Chrome/Edge 123, Firefox 121, Safari 17.5).

## Installieren

1. Ordner anlegen und die Compose-Vorlage der gewünschten Version holen. Die Versionen stehen unter [Releases](https://github.com/KaeriChris/katzalog/releases):

   ```sh
   VERSION=0.1.0-beta.4
   sudo install -d -o "$USER" /opt/knowledgebase
   cd /opt/knowledgebase
   curl -fLO "https://raw.githubusercontent.com/KaeriChris/katzalog/v$VERSION/compose.yaml"
   ```

2. Hauptschlüssel erzeugen. Er gehört dem Benutzer `10001`, unter dem die App läuft:

   ```sh
   install -d -m 0700 secrets
   (umask 077 && head -c 32 /dev/urandom | base64 > secrets/kb_master_key)
   sudo cat secrets/kb_master_key   # jetzt in den Passwort-Manager übernehmen
   sudo chown 10001:10001 secrets/kb_master_key && sudo chmod 0400 secrets/kb_master_key
   ```

   **Ohne diesen Schlüssel sind Daten und Backups verloren.** Er steckt in keinem Backup, also getrennt davon aufbewahren. Wer lieber nach jedem Neustart eine Passphrase eingibt, nimmt den [Tresor-Modus](betrieb.md#tresor-modus-passphrase); das geht nur vor der Einrichtung.

3. Datei `.env` anlegen. Die Zeile mit `KB_IMAGE` steht fertig im Release. Wer die Herkunft des Images prüfen will: [Signatur](betrieb.md#versionen-und-releases). Mit der Prüfsumme (`@sha256:…`) startet nur genau dieses Image:

   ```sh
   KB_BIND_ADDRESS=192.168.1.10
   KB_IMAGE=ghcr.io/kaerichris/katzalog:<Version>@sha256:…
   ```

   Oft nützlich: `KB_TRUSTED_HOSTS=kb.home.arpa`, wenn die App über einen Namen erreichbar sein soll. Alle Werte: [Konfiguration](betrieb.md#konfiguration).

4. Starten und den Einmal-Code aus dem Log holen:

   ```sh
   docker compose pull
   docker compose up -d --no-build
   docker compose logs knowledgebase | grep -E 'Einrichtungs-Code|Fingerabdruck'
   ```

5. Im Browser `https://192.168.1.10:8080/` öffnen. Der Browser warnt vor dem selbst signierten Zertifikat: den SHA-256-Fingerabdruck im Zertifikatsdialog mit dem aus dem Log vergleichen, dann bestätigen. Ein eigenes Zertifikat: [HTTPS](betrieb.md#https). Auf dem Server selbst ebenfalls diese Adresse nehmen, `localhost` wird [abgewiesen](betrieb.md#netz-wer-darf-rein).
6. Code eingeben und dem Assistenten folgen ([Einrichtung](betrieb.md#einrichtung)).
7. Danach gleich ein [Backup](#backup) erstellen und das [Einspielen](#backup-einspielen) einmal proben.

Hängt der Server am Internet, zusätzlich die [Regel gegen ausgehende Verbindungen](betrieb.md#netz-kein-weg-nach-draußen) setzen und bei `KB_BIND_ADDRESS` nie `0.0.0.0` eintragen: Docker-Ports umgehen `ufw`.

### Image selbst bauen

Statt Schritt 1 das ganze Repository holen (Git ab 2.30), `KB_IMAGE` weglassen, Schritt 2 und 3 wie oben, dann bauen:

```sh
sudo install -d -o "$USER" /opt/knowledgebase
git clone --branch v0.1.0-beta.4 https://github.com/KaeriChris/katzalog.git /opt/knowledgebase
cd /opt/knowledgebase
docker compose up -d --build   # der erste Bau dauert einige Minuten
```

Der Bau lädt das Sprachmodell (etwa 135 MB) von `huggingface.co` und prüft es gegen eine feste Prüfsumme. Im Betrieb lädt die App nichts nach.

## Hinter einem Reverse Proxy

Der Proxy übernimmt HTTPS, die App hängt nur noch in einem internen Netz ohne Weg nach draußen. Beispiel mit Caddy und eigenem Zertifikat (`secrets/tls.crt`, `secrets/tls.key`), getestet am 23.12.2026.

`compose.override.yaml` neben `compose.yaml`; Compose liest sie von selbst mit:

```yaml
services:
  knowledgebase:
    ports: !reset []
    networks: !override [kb-intern]
  proxy:
    image: caddy:2
    restart: unless-stopped
    ports:
      - "${KB_BIND_ADDRESS}:443:443"
    volumes:
      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - ./secrets/tls.crt:/certs/tls.crt:ro
      - ./secrets/tls.key:/certs/tls.key:ro
      - caddy-data:/data
    networks:
      kb-intern: { ipv4_address: 172.30.7.2 }
      kb-proxy: {}

networks:
  kb-net: !reset null
  kb-intern:
    internal: true
    ipam:
      # ip_range hält die feste Adresse des Proxys frei.
      config: [{ subnet: 172.30.7.0/24, ip_range: 172.30.7.128/25 }]
  kb-proxy:
    ipam:
      config: [{ subnet: 172.30.8.0/24, gateway: 172.30.8.1 }]

volumes:
  caddy-data:
```

`Caddyfile`:

```
{
	auto_https disable_redirects
}

kb.home.arpa {
	tls /certs/tls.crt /certs/tls.key {
		protocols tls1.3
	}
	header Strict-Transport-Security "max-age=63072000"

	# Ohne echte Quelladresse käme jeder mit der Gateway-Adresse an.
	@gateway remote_ip 172.30.8.1
	abort @gateway

	reverse_proxy knowledgebase:8080
}
```

Zusätzlich in `.env`:

```sh
KB_TLS=off
KB_TRUSTED_PROXIES=172.30.7.2
KB_TRUSTED_HOSTS=kb.home.arpa
```

Die App ist dann unter `https://kb.home.arpa/` erreichbar. Bei `KB_TRUSTED_PROXIES` nur die Adresse des Proxys eintragen, nie ein ganzes Netz mit anderen Rechnern: Wer dort steht, bestimmt, welche Client-Adresse die App sieht.

Die App prüft das Netz des Clients nur anhand dessen, was der Proxy meldet. Er muss also die **echte Quelladresse** sehen. Bei Rootless-Docker mit dem Standard-Porttreiber und bei Aufrufen über `localhost` sieht er stattdessen die Gateway-Adresse des Docker-Netzes, und die gilt der App als privat. Die Regel `@gateway` weist solche Verbindungen ab; ohne sie wäre die App auf einem Server am Internet für jeden erreichbar.

Andere Proxys müssen diese Sperre ebenfalls haben, `Host` unverändert weitergeben, `X-Forwarded-For` setzen und große Uploads zulassen (nginx: `client_max_body_size 512m`, `proxy_request_buffering off`). Für die Live-Aktualisierung darf der Proxy Antworten nicht sammeln und ruhige Verbindungen erst nach mehr als 30 Sekunden trennen; Caddy und nginx tun das ohne weitere Einstellung.

## Update

1. Die Änderungen im [Release](https://github.com/KaeriChris/katzalog/releases) lesen, auch die der übersprungenen Versionen.
2. Unter **Verwaltung → Backup** ein Backup erstellen und herunterladen. Damit geht es zurück, falls etwas nicht stimmt.
3. `compose.yaml` der neuen Version holen (Schritt 1 der Installation). Eigene Anpassungen gehören deshalb in `.env` oder `compose.override.yaml`, nicht in diese Datei.
4. In `.env` bei `KB_IMAGE` die neue Zeile aus dem Release eintragen.
5. `docker compose pull && docker compose up -d --no-build`
6. Mit `docker compose ps` prüfen, ob nach etwa einer halben Minute `healthy` dasteht, und einmal anmelden. Die Version steht unten auf jeder Seite.

Wer selbst baut: `git fetch --tags && git checkout v<Version>`, dann `docker compose up -d --build`.

Passt die Datenbank nicht mehr zur neuen Version, stellt die App sie beim Start um und legt vorher eine Kopie der Datenbank unter `/data/db/backups/` an (die letzten 5 bleiben). Debian-Updates für das Image kommen mit dem nächsten Release.

### Von Knowledgebase zu Katzalog

Bis `0.1.0-beta.3` hieß die App Knowledgebase. Das Update läuft wie oben, Daten, Konten, Schlüssel und Backups bleiben. Dabei beachten:

- **`KB_IMAGE` ganz ersetzen**, nicht nur die Versionsnummer: Neue Versionen liegen unter `ghcr.io/kaerichris/katzalog`. Unter `ghcr.io/kaerichris/pupiknows` bleiben nur die alten bis `0.1.0-beta.3`. Auch der Tag `beta` bleibt dort stehen; wer ihn eingetragen hat, bekäme ohne die Änderung keine Updates mehr, und auch keine Fehlermeldung.
- **Technische Namen bleiben:** Compose-Projekt, Dienst und Programm heißen weiter `knowledgebase`, ebenso die Datenbank, die Backup-Dateien (`knowledgebase-….kbb`) und der Ordner `/opt/knowledgebase`. An ihnen hängen das Volume mit den Daten, eigene Ergänzungen und der Rückweg auf eine ältere Version. Also nichts davon umbenennen: Mit einem anderen Projektnamen legt Compose ein neues, leeres Volume an. Die Daten sind dann nicht weg, liegen aber noch im alten.
- **Wer selbst baut:** `git remote set-url origin https://github.com/KaeriChris/katzalog.git`. Das selbst gebaute Image heißt jetzt `katzalog:local`; das alte lässt sich nach dem Update mit `docker image rm knowledgebase:local` entfernen.
- Das selbst signierte Zertifikat bleibt bis zu seiner Erneuerung und nennt so lange den alten Namen.

## Zurück auf die alte Version

Eine ältere Version öffnet eine umgestellte Datenbank nicht („kein Downgrade“ im Log). Alles, was seit dem Update dazukam, geht beim Zurückgehen verloren.

**Mit dem Backup von vor dem Update** (empfohlen, enthält auch die Dateien):

1. `docker compose stop`
2. In `.env` bei `KB_IMAGE` wieder die alte Version eintragen und deren `compose.yaml` holen. Bis `0.1.0-beta.3` heißt das Image `ghcr.io/kaerichris/pupiknows`; am sichersten ist die ganze Zeile aus dem alten Release.
3. Das Backup [einspielen](#backup-einspielen) und starten.

**Ohne dieses Backup** bleibt die Kopie der Datenbank, die beim Update entstanden ist. Dateien, die seit dem Update endgültig gelöscht wurden, fehlen dann. Umgekehrt kennt die Kopie Dateien nicht, die seit dem Update dazukamen: Versionen bis `0.1.0-beta.2` löschen sie beim Start, neuere nach 30 Tagen. Die Befehle unten legen deshalb neben der jetzigen Datenbank auch alle Dateien beiseite (als zweiter Verweis auf dieselben Daten, das braucht kaum Platz). Schritt 1 und 2 wie oben, danach:

```sh
docker compose run --rm --entrypoint ls knowledgebase /data/db/backups
docker compose run --rm --entrypoint sh knowledgebase -ec '
  test -f "/data/db/backups/$1"
  mkdir /data/vor-rueckweg
  cp -al /data/blobs /data/vor-rueckweg/blobs
  mv /data/db/knowledgebase.db* /data/vor-rueckweg/
  cp "/data/db/backups/$1" /data/db/knowledgebase.db
  echo Fertig.' sh pre-migration-v20-1798022016.db
```

Den Namen in der letzten Zeile durch einen aus der Liste ersetzen; `v20` ist der Stand der Datenbank vor dem Update. Erst wenn „Fertig.“ erscheint, mit `docker compose up -d --no-build` starten. Läuft alles und wird der neuere Stand nicht mehr gebraucht, den Ordner löschen: `docker compose run --rm --entrypoint rm knowledgebase -r /data/vor-rueckweg`. Bis dahin belegen auch gelöschte Dateien noch Platz.

**Doch wieder vor auf den neueren Stand:** solange `/data/vor-rueckweg` da ist. Was in der Zwischenzeit in der alten Version geändert wurde, fehlt danach. `docker compose stop`, in `.env` wieder die neuere Version eintragen und deren `compose.yaml` holen, dann:

```sh
docker compose run --rm --entrypoint sh knowledgebase -ec '
  test -f /data/vor-rueckweg/knowledgebase.db
  mkdir /data/vor-vorweg
  mv /data/db/knowledgebase.db* /data/vor-vorweg/
  mv /data/vor-rueckweg/knowledgebase.db* /data/db/
  cp -al --update=none /data/vor-rueckweg/blobs/. /data/blobs/
  echo Fertig.'
```

Nach „Fertig.“ starten. Läuft alles, beide Ordner löschen (`/data/vor-rueckweg` und `/data/vor-vorweg`).

## Backup

Unter **Verwaltung → Backup** erstellen, prüfen und herunterladen, am besten nach festem Rhythmus: Einen Zeitplan gibt es noch nicht. Einzelheiten: [Backups](betrieb.md#backup).

Für den Ernstfall braucht es drei Dinge, getrennt voneinander aufbewahrt:

| Was | Wo es liegt | Im Backup enthalten? |
| --- | --- | --- |
| Backup-Datei (`.kbb`) | heruntergeladen, auf einem anderen Gerät | – |
| Hauptschlüssel oder Passphrase | Passwort-Manager | **nein** |
| `.env`, `compose.yaml`, `compose.override.yaml`, eigenes Zertifikat | Kopie des Ordners `/opt/knowledgebase` ohne `secrets/kb_master_key` | nein |

Netze und Hostnamen, die in der Oberfläche ergänzt wurden, sind ebenfalls nicht enthalten und werden nach dem Einspielen neu eingetragen.

## Backup einspielen

Geht nur auf dem Server, nicht in der Oberfläche: Ein gekapertes Admin-Konto kann so nicht alles überschreiben.

```sh
docker compose stop
# Backup, das noch im Volume liegt (erst die Namen anzeigen):
docker compose run --rm --entrypoint ls knowledgebase /data/backups
docker compose run --rm knowledgebase restore /data/backups/knowledgebase-20261223-021500.kbb
# oder eine heruntergeladene Datei (muss für alle lesbar sein, sie ist verschlüsselt):
chmod a+r backup.kbb
docker compose run --rm -v "$PWD/backup.kbb:/backup.kbb:ro" knowledgebase restore /backup.kbb
docker compose up -d --no-build
```

- Der Befehl prüft das ganze Backup und packt es daneben aus. Erst wenn alles stimmt, tauscht er es gegen die vorhandenen Daten. Passt der Schlüssel nicht oder ist die Datei beschädigt, ändert sich nichts. Wird der Tausch selbst unterbrochen, bringt ihn der nächste Start zu Ende.
- Läuft die App noch, bricht er ab (`/data/lock`). Ein zweiter Server auf demselben Volume startet aus demselben Grund nicht.
- Im Tresor-Modus fragt er nach der Passphrase, die beim Erstellen galt. Sie gilt danach auch wieder für die App.
- Die bisherigen Daten liegen danach unter `/data/before-restore-…`. Wenn alles stimmt, löschen: `docker compose run --rm --entrypoint sh knowledgebase -c 'rm -r /data/before-restore-*'`. Der Platz muss für beide Stände reichen.
- Alle Sitzungen enden. Konten, Passwörter und Rechte sind wieder die vom Zeitpunkt des Backups: seitdem gesperrte Konten und entzogene Rechte prüfen.
- Ein Backup einer älteren Version geht; die Datenbank wird beim nächsten Start angepasst. Eines aus einer neueren Version wird abgelehnt.

### Auf einem neuen Server

1. Schritt 1 und 3 der [Installation](#installieren), aber noch nicht starten.
2. Statt einen neuen Schlüssel zu erzeugen, den alten zurücklegen:

   ```sh
   install -d -m 0700 secrets
   (umask 077 && cat > secrets/kb_master_key)   # einfügen, Enter, dann Strg+D
   sudo chown 10001:10001 secrets/kb_master_key && sudo chmod 0400 secrets/kb_master_key
   ```

3. Die heruntergeladene Datei wie oben einspielen, dann `docker compose up -d --no-build`. Der Einrichtungs-Assistent entfällt, es gelten die alten Konten.

So lässt sich das Einspielen auch gefahrlos auf einem anderen Rechner proben, bevor es darauf ankommt.

## Entfernen

`docker compose down` entfernt den Container und behält die Daten. **`docker compose down -v` löscht auch alle Daten und die Backups im Volume**, endgültig.

## Wenn etwas nicht geht

Zuerst ins Log sehen: `docker compose logs --tail 50 knowledgebase`.

| Zeichen | Ursache und Abhilfe |
| --- | --- |
| `KB_BIND_ADDRESS in .env setzen` | `.env` fehlt oder liegt nicht neben `compose.yaml`. |
| `cannot assign requested address` beim Start | `KB_BIND_ADDRESS` ist keine Adresse dieses Servers. |
| Verbindung bricht sofort ab | Das Netz des Geräts ist nicht erlaubt (Log: „nicht erlaubtes Netz“). VPN-Netze in `KB_ALLOWED_NETWORKS` ergänzen. Oder: Aufruf über `localhost` statt über die Adresse des Servers, oder `http://` statt `https://`. |
| „Ungültige Anfrage“ | Der Name in der Adresszeile fehlt in `KB_TRUSTED_HOSTS`, oder der Proxy setzt kein `X-Forwarded-For`. Der Grund steht im Log. |
| Startet nicht: „Schlüsseldatei nicht lesbar“ oder „hat Rechte …“ | Besitzer und Rechte wie in Schritt 2 der Installation setzen. |
| Startet nicht: „falscher Schlüssel oder beschädigte Datei“ | In `secrets/` liegt nicht der Schlüssel, mit dem die Daten angelegt wurden. |
| Startet nicht: „kein Downgrade“ | Siehe [Zurück auf die alte Version](#zurück-auf-die-alte-version). |
| Startet nicht: „Die Datenbank fehlt oder ist leer“ | Unter `/data/db/` liegt keine Datenbank, die Dateien sind aber noch da. Datenbank zurücklegen oder ein Backup einspielen; nichts löschen. |
| Einrichtungs-Code wird abgelehnt | Er gilt nur bis zum Neustart; im Log gilt der letzte. |
| Alle Admin-Passwörter vergessen | Es gibt keinen Notzugang. Ein Backup einspielen, dessen Passwörter bekannt sind. |
