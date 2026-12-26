# Katzalog

Selbst gehosteter Wissensspeicher in einem Container: Notizen, Boards, Ablage für Dateien und Screenshots, Suche. Komplett offline, mehrere Benutzer, Web-Oberfläche, auf Debian 13.

> Status: Beta. Fertig sind Benutzer, Bereiche, Dateiablage mit Ordnern, Regeln zum Sortieren, Tags, Notizen mit Versionen, Boards, Suche (auch nach ähnlichen Inhalten) und Backup. Links zwischen Notizen folgen.

Das Projekt hat keine Lizenz. Es gibt keinen Support; Issues und Pull Requests von außen sind nicht vorgesehen. Das Repository nutzt Git-Objekte mit SHA-256 (Git ab 2.30).

Bis `0.1.0-beta.3` hieß die App Knowledgebase und das Repository `pupiknows`. Was beim Umstieg zu tun ist: [Update](docs/installation.md#von-knowledgebase-zu-katzalog).

## Installieren

Mit dem fertigen Image oder selbst gebaut, samt Update und Backup: [`docs/installation.md`](docs/installation.md).

## Ausprobieren

Mini-Demo mit Beispieldaten: `docker compose -f compose.demo.yaml up --build`, dann https://localhost:8443. Details und Demo-Konten: [`docs/betrieb.md`](docs/betrieb.md#mini-demo-zum-ausprobieren). Nie mit echten Daten benutzen.

## Aufbau

| Pfad | Inhalt |
| --- | --- |
| `crates/kb-server` | Hauptprozess (`knowledgebase`): Webserver, Oberfläche, Datenbank |
| `crates/kb-extract` | isolierter Hilfsprozess (`kb-extract`): liest hochgeladene Dateien und rechnet mit dem Sprachmodell, läuft mit Landlock, Seccomp und Limits |
| `docs/` | [Installation, Update, Backup](docs/installation.md), [Betrieb](docs/betrieb.md), [Kryptografie](docs/kryptografie.md) |
| `CHANGELOG.md` | Änderungen je Version, Text der Releases |

## Entwickeln

Voraussetzung: Rust laut `rust-toolchain.toml` (rustup installiert die Version automatisch).

```sh
cargo build --locked   # vor den Tests: sie starten das gebaute kb-extract
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

Regeln: kein `unsafe` (außer begründet und dokumentiert im Hilfsprozess), keine `unwrap`/`expect`/`panic` im Produktionscode, jede neue Abhängigkeit braucht eine Begründung im PR.
