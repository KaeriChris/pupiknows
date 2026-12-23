# Mitgelieferte Daten

## `common-passwords.txt`

Häufige Passwörter mit 15 bis 128 Zeichen, kleingeschrieben, sortiert, ohne
Doppelte. Neue Passwörter werden dagegen geprüft (ASVS 6.2.11).
Kürzere Einträge fehlen bewusst, weil die App ohnehin mindestens 15 Zeichen verlangt.

Quelle: [SecLists](https://github.com/danielmiessler/SecLists) (MIT-Lizenz, siehe `SecLists-LICENSE`,
Copyright (c) 2018 Daniel Miessler), Commit
`5f007371eecc99c4a2c335b806f78cf5fc03cf57` vom 18.12.2026, Ordner
`Passwords/Common-Credentials`:

- `Pwdb_top-1000000.txt`
- `xato-net-10-million-passwords-1000000.txt`
- `100k-most-used-passwords-NCSC.txt`
- `Language-Specific/German_common-password-list-top-100000.txt`

Erzeugt mit: UTF-8 dekodieren (ungültige Zeilen verwerfen), `str.lower()`,
Länge 15 bis 128, nur druckbare Zeichen ohne Rand-Leerzeichen, nach Bytes sortieren.
