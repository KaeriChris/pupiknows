//! `knowledgebase restore <Datei>`: spielt ein Backup ein.
//!
//! Das geht bewusst nur hier und nicht in der Oberfläche:
//! Ein gekapertes Admin-Konto kann so nicht alles überschreiben.

use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::fd::AsFd,
    path::Path,
    process::ExitCode,
};

use rustix::termios::{self, LocalModes, OptionalActions};
use zeroize::Zeroizing;

use crate::{
    backup::{self, BackupError, Keys},
    config::{Config, KeyMode},
    keys::MasterKey,
    lock, password,
    vault::Vault,
};

/// Führt den Befehl aus.
pub fn run(config: &Config, file: Option<&Path>) -> ExitCode {
    let Some(file) = file else {
        say("Aufruf: knowledgebase restore <Backup-Datei>");
        return ExitCode::FAILURE;
    };
    match restore(config, file) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(&format!("Einspielen nicht möglich: {e}"));
            ExitCode::FAILURE
        }
    }
}

fn restore(config: &Config, file: &Path) -> Result<(), String> {
    let _lock = lock::take(&config.data_dir).map_err(|e| e.to_string())?;
    let vault = backup::vault_of(file).map_err(|e| open_error(&e, file))?;
    let master = match &config.key_mode {
        KeyMode::File(p) if vault.is_empty() => {
            MasterKey::from_file(p).map_err(|e| e.to_string())?
        }
        KeyMode::Passphrase if !vault.is_empty() => {
            let vault = std::str::from_utf8(&vault)
                .ok()
                .and_then(Vault::parse)
                .ok_or("Das Backup enthält eine unbekannte Tresor-Datei")?;
            let passphrase = read_passphrase().map_err(|e| e.to_string())?;
            vault
                .derive_blocking(passphrase.as_bytes())
                .map_err(|e| e.to_string())?
        }
        KeyMode::File(_) => {
            return Err(
                "Das Backup stammt aus dem Tresor-Modus; dafür KB_KEY_MODE=passphrase setzen"
                    .into(),
            );
        }
        KeyMode::Passphrase => {
            return Err(
                "Das Backup gehört zu einer Schlüsseldatei; dafür KB_KEY_MODE=file setzen".into(),
            );
        }
    };
    let keys = Keys::new(&master).map_err(|e| e.to_string())?;
    say("Backup wird geprüft und ausgepackt; das kann dauern.");
    let (report, old) =
        backup::restore(&config.data_dir, file, &keys).map_err(|e| e.to_string())?;
    if report.damaged > 0 {
        say(&format!(
            "Achtung: {} von {} Dateien fehlten schon beim Sichern oder waren beschädigt.",
            report.damaged, report.files
        ));
    }
    if let Some(old) = old {
        say(&format!(
            "Die bisherigen Daten liegen in {}. Den Ordner löschen, wenn alles stimmt.",
            old.display()
        ));
    }
    say(&format!(
        "Backup eingespielt, Dateien: {}. Die App kann wieder starten; alle melden sich neu an.",
        report.files
    ));
    Ok(())
}

/// Häufige Fehler beim Öffnen in Klartext. Der Pfad gilt im Container, nicht auf
/// dem Host; das ist beim Einbinden mit `-v` leicht zu verwechseln.
fn open_error(e: &BackupError, file: &Path) -> String {
    let BackupError::Io(io) = e else {
        return e.to_string();
    };
    let file = file.display();
    match io.kind() {
        io::ErrorKind::NotFound => format!("{file} gibt es im Container nicht"),
        io::ErrorKind::PermissionDenied => format!(
            "{file} ist für die App nicht lesbar; auf dem Host „chmod a+r“ für die Datei ausführen"
        ),
        // Fehlt die Datei auf dem Host, legt Docker beim Einbinden einen Ordner an.
        io::ErrorKind::IsADirectory => format!(
            "{file} ist ein Ordner. Beim Einbinden mit -v stimmt vermutlich der Pfad auf dem \
             Host nicht"
        ),
        _ => e.to_string(),
    }
}

/// Schreibt eine Meldung immer auf die Fehlerausgabe, egal wie `KB_LOG` steht:
/// Der Befehl läuft im Terminal, sein Ergebnis gehört nicht ins Protokoll.
fn say(text: &str) {
    // Ist die Ausgabe geschlossen, liest auch niemand mit.
    let _ = writeln!(io::stderr(), "{text}");
}

/// Liest die Passphrase von der Eingabe; im Terminal ohne sie anzuzeigen.
/// Bewusst am Puffer von `io::stdin()` vorbei: Dort bliebe sie bis zum Ende des
/// Prozesses im Speicher.
fn read_passphrase() -> io::Result<Zeroizing<String>> {
    let stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    if !stdin.is_terminal() {
        say("Passphrase wird von der Standardeingabe gelesen.");
        return read_line(stdin);
    }
    say("Passphrase eingeben (sie wird nicht angezeigt), dann Enter:");
    let before = termios::tcgetattr(&stdin)?;
    let mut quiet = before.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    termios::tcsetattr(&stdin, OptionalActions::Flush, &quiet)?;
    let line = read_line(&stdin);
    // Verwirft den Rest einer zu langen Zeile, sonst landet er in der Shell.
    termios::tcsetattr(&stdin, OptionalActions::Flush, &before)?;
    line
}

/// Eine Zeile ohne Zeilenende, höchstens so lang wie eine Passphrase. Liest
/// einzeln, damit nichts in einem Puffer zurückbleibt.
fn read_line(mut from: impl Read) -> io::Result<Zeroizing<String>> {
    // Einmal reserviert, damit keine Kopien im Speicher zurückbleiben.
    let mut line = Zeroizing::new(Vec::with_capacity(password::MAX_BYTES));
    let mut byte = Zeroizing::new([0u8; 1]);
    loop {
        match from.read_exact(byte.as_mut_slice()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        match *byte {
            [b'\n'] => break,
            _ if line.len() == password::MAX_BYTES => {
                return Err(io::Error::other("Passphrase zu lang"));
            }
            [b] => line.push(b),
        }
    }
    let text = std::str::from_utf8(&line)
        .map_err(|_| io::Error::other("Passphrase ist kein gültiger Text"))?;
    Ok(Zeroizing::new(text.trim_end_matches('\r').to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_errors_name_the_cause() {
        let dir = tempfile::tempdir().unwrap();
        let message = |p: &Path| open_error(&backup::vault_of(p).unwrap_err(), p);
        assert!(message(&dir.path().join("x.kbb")).contains("gibt es im Container nicht"));
        assert!(message(dir.path()).contains("ist ein Ordner"));
        let other = dir.path().join("notiz.txt");
        std::fs::write(&other, "kein Backup, aber lang genug für den Kopf").unwrap();
        assert_eq!(message(&other), BackupError::NotABackup.to_string());
    }

    #[test]
    fn reads_one_line() {
        let line = |s: &str| read_line(s.as_bytes()).map(|l| l.to_string());
        assert_eq!(line("ein Satz\r\nmehr").unwrap(), "ein Satz");
        assert_eq!(line(" mit Rand ").unwrap(), " mit Rand ");
        assert!(line(&"x".repeat(password::MAX_BYTES + 1)).is_err());
    }
}
