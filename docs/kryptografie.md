# Kryptografie

Übersicht aller Schlüssel, Verfahren und Geheimnisse der App (Inventar nach OWASP ASVS 5.0, V11.1). Wer ein Verfahren ändert, ändert diese Liste mit.

## Schlüssel und Geheimnisse

| Was | Entstehung | Wo es liegt | Lebensdauer |
| --- | --- | --- | --- |
| **Hauptschlüssel** (Schlüsseldatei) | vom Betreiber, 32 Zufallsbytes in Base64 | `secrets/kb_master_key` auf dem Host, im Container als Docker-Secret; im Speicher, solange die App läuft | solange die Daten bestehen |
| **Hauptschlüssel** (Tresor-Modus) | Argon2id aus der Passphrase, Salz 32 Byte | nur im Speicher; Salz und Parameter in `/data/db/vault` | bis zum Neustart, dann neu abgeleitet |
| Datenbank, Dateien, Dateinamen, Backup-Prüfsumme: vier **abgeleitete Schlüssel** zu je 256 Bit | HKDF-SHA-256 aus dem Hauptschlüssel, je Zweck eigene Kennung | nur im Speicher | wie der Hauptschlüssel |
| **TLS-Schlüssel** (selbst signiert) | ECDSA P-256, von der App erzeugt | `/data/tls/key.pem`, Rechte `0600`, unverschlüsselt | 397 Tage, Erneuerung 30 Tage vorher |
| **TLS-Schlüssel** (eigenes Zertifikat) | vom Betreiber | Pfad aus `KB_TLS_KEY_FILE` | Sache des Betreibers |
| **Sitzungs-Token** | 32 Zufallsbytes | im Cookie des Browsers; in der Datenbank nur als SHA-256 | 12 Stunden ohne Aktivität, höchstens 14 Tage (einstellbar); neu bei jeder Bestätigung des Passworts |
| **Geräte-Token** (bekannte Geräte, nur für die Bremse bei der Anmeldung) | 32 Zufallsbytes, neu bei jeder Anmeldung | im Cookie des Browsers; in der Datenbank nur als SHA-256 | 180 Tage ab der letzten Anmeldung |
| **CSRF-Token** | 32 Zufallsbytes je Sitzung | in der verschlüsselten Datenbank und in den Formularen | wie die Sitzung |
| **Passwörter** | von den Benutzern | in der verschlüsselten Datenbank nur als Argon2id-Hash mit eigenem Salz | bis zur Änderung |
| **Einrichtungs-Code** | 12 Zeichen, knapp 60 Bit | im Speicher und im Log | bis zum Abschluss der Einrichtung oder Neustart |

Zufallswerte, die die App selbst erzeugt (Token, Codes, Salze, Nonces der Dateien), kommen vom Betriebssystem (`getrandom`). Eigene Zufallsgeneratoren, die ihren Startwert vom Betriebssystem holen, haben `aws-lc-rs` (TLS-Schlüssel und Sitzungen) und `libcrypto` (Initialisierungsvektoren der Datenbankseiten).

## Verfahren

| Zweck | Verfahren | Umsetzung |
| --- | --- | --- |
| Datenbank | SQLCipher 4: AES-256-CBC mit HMAC-SHA-512 je Seite; Schlüssel wird direkt übergeben, ohne weitere Ableitung | `rusqlite` mit SQLCipher, AES und HMAC aus `libcrypto` (OpenSSL) von Debian |
| Dateien | XChaCha20-Poly1305 in Blöcken zu 64 KiB; Nonce aus 19 Zufallsbytes je Datei, Blockzähler und Ende-Kennzeichen, der Dateikopf ist mitgeschützt | `chacha20poly1305` |
| Namen der Dateien | HMAC-SHA-256 über die SHA-256 des Inhalts | `hmac`, `sha2` |
| Unversehrtheit der Dateien | dazu Größe und SHA-256 aus der Datenbank | `sha2` |
| Backups | Inhalt verschlüsselt wie auf dem Server; HMAC-SHA-256 über den Kopf und über die ganze Datei, geprüft vor dem Einspielen | `hmac`, `sha2` |
| Schlüsselableitung | HKDF-SHA-256 | `hkdf` |
| Passwörter | Argon2id, 46 MiB, 1 Durchlauf, 1 Spur | `argon2` |
| Passphrase im Tresor-Modus | Argon2id, 256 MiB, 2 Durchläufe, 1 Spur | `argon2` |
| HTTPS | nur TLS 1.3 mit AES-GCM oder ChaCha20-Poly1305; Schlüsseltausch X25519MLKEM768, ersatzweise klassische Kurven. Hinter einem Reverse Proxy (`KB_TLS=off`) bestimmt der Proxy das Verfahren | `rustls` mit `aws-lc-rs` |
| Vergleich von Geheimnissen | in konstanter Zeit | `subtle` |

Schlüssel werden beim Verwerfen aus dem Speicher gelöscht (`zeroize`). Die genauen Versionen der Bibliotheken stehen in `Cargo.lock` und in der Stückliste am Release. `cargo-deny` und `cargo-audit` prüfen sie bei jeder Änderung und wöchentlich auf bekannte Lücken.

## Was nicht geschützt ist

- **Laufende App:** Wer Root auf dem Host ist, kommt an Hauptschlüssel und Inhalte, auch im Tresor-Modus, solange die App entsperrt ist.
- **Klartext auf dem Datenträger:** TLS-Schlüssel und die zusätzlichen Netze und Hostnamen (`/data/settings/access`), weil beides schon vor dem Entsperren gebraucht wird. Anzahl, Größe und Zeitpunkt der Dateien sind sichtbar.
- **Log:** enthält Adressen, Zeitpunkte, Pfade und Benutzernamen, aber keine Passwörter, Suchbegriffe oder Inhalte. Wird bei der Anmeldung ein unbekannter Name eingegeben, steht er nicht im Log; es könnte ein vertipptes Passwort sein. Der Einrichtungs-Code steht darin, bis er verfällt.

## Schlüssel wechseln

Ein Wechsel des Hauptschlüssels oder der Passphrase für vorhandene Daten ist noch **nicht möglich**; alles müsste neu verschlüsselt werden. Ist der Hauptschlüssel in falsche Hände geraten, zusammen mit dem Volume oder einem Backup, gelten die Inhalte als gelesen. Dann mit neuem Schlüssel neu installieren, die Dateien neu ablegen, alte Volumes und Backups löschen und alle Passwörter ändern.

Einzeln ersetzen lassen sich:

- **TLS-Schlüssel:** `/data/tls/` löschen und neu starten, oder die eigenen Dateien austauschen und neu starten.
- **Sitzungen:** unter **Konto** oder **Verwaltung → Benutzer** beenden.
- **Passwörter:** unter **Konto**, für andere unter **Verwaltung → Benutzer**.

Verfahren lassen sich später austauschen: Dateien, Backups und Tresor-Datei beginnen mit einer Kennung samt Formatversion, die Ableitung der Schlüssel trägt `v1` in ihrer Kennung, und Argon2-Hashes enthalten ihre Parameter.

## Quantencomputer

- **Gespeicherte Daten** nutzen nur symmetrische Verfahren mit 256-Bit-Schlüsseln und SHA-2. Dafür ist nach heutigem Stand kein Wechsel nötig.
- **Übertragung:** Der Schlüsseltausch ist hybrid (X25519MLKEM768), wenn der Browser ihn kann. Heute mitgeschnittene Verbindungen bleiben dann auch später geschützt.
- **Zertifikat:** ECDSA P-256 ist nicht quantensicher. Das betrifft nur die Echtheit im Moment der Verbindung, nicht früher Mitgeschnittenes. Umstellen, sobald Browser und `rustls` Zertifikate mit ML-DSA unterstützen; bei jeder neuen Hauptversion von `rustls` prüfen.
