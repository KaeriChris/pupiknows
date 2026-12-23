//! `knowledgebase restore <Datei>`: spielt ein Backup ein.
//!
//! Das geht bewusst nur hier und nicht in der Oberfläche:
//! Ein gekapertes Admin-Konto kann so nicht alles überschreiben.

use std::{
    io::{self, BufRead, IsTerminal},
    path::Path,
    process::ExitCode,
};

use rustix::termios::{self, LocalModes, OptionalActions};
use zeroize::Zeroizing;

use crate::{
    backup::{self, Keys},
    config::{Config, KeyMode},
    keys::MasterKey,
    lock, password,
    vault::Vault,
};

/// Führt den Befehl aus.
pub fn run(config: &Config, file: Option<&Path>) -> ExitCode {
    let Some(file) = file else {
        tracing::error!("Aufruf: knowledgebase restore <Backup-Datei>");
        return ExitCode::FAILURE;
    };
    match restore(config, file) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("Einspielen nicht möglich: {e}");
            ExitCode::FAILURE
        }
    }
}

fn restore(config: &Config, file: &Path) -> Result<(), String> {
    let _lock = lock::take(&config.data_dir).map_err(|e| e.to_string())?;
    let vault = backup::vault_of(file).map_err(|e| e.to_string())?;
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
    tracing::info!("Backup wird geprüft und ausgepackt; das kann dauern");
    let (report, old) =
        backup::restore(&config.data_dir, file, &keys).map_err(|e| e.to_string())?;
    if report.damaged > 0 {
        tracing::warn!(
            anzahl = report.damaged,
            "Einige Dateien fehlten schon beim Sichern oder waren beschädigt"
        );
    }
    if let Some(old) = old {
        tracing::info!(
            ordner = %old.display(),
            "Die bisherigen Daten sind aufgehoben. Den Ordner löschen, wenn alles stimmt"
        );
    }
    tracing::info!(
        dateien = report.files,
        "Backup eingespielt. Die App kann wieder starten; alle melden sich neu an"
    );
    Ok(())
}

/// Liest die Passphrase von der Eingabe; im Terminal ohne sie anzuzeigen.
fn read_passphrase() -> io::Result<Zeroizing<String>> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return read_line(stdin.lock());
    }
    tracing::info!("Passphrase eingeben (sie wird nicht angezeigt), dann Enter");
    let before = termios::tcgetattr(&stdin)?;
    let mut quiet = before.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    termios::tcsetattr(&stdin, OptionalActions::Flush, &quiet)?;
    let line = read_line(stdin.lock());
    termios::tcsetattr(&stdin, OptionalActions::Now, &before)?;
    line
}

/// Eine Zeile ohne Zeilenende, höchstens so lang wie eine Passphrase.
fn read_line(from: impl BufRead) -> io::Result<Zeroizing<String>> {
    // Einmal reserviert, damit keine Kopien im Speicher zurückbleiben.
    let mut line = Zeroizing::new(Vec::with_capacity(password::MAX_BYTES));
    for b in from.bytes() {
        match b? {
            b'\n' => break,
            _ if line.len() == password::MAX_BYTES => {
                return Err(io::Error::other("Passphrase zu lang"));
            }
            b => line.push(b),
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
    fn reads_one_line() {
        let line = |s: &str| read_line(s.as_bytes()).map(|l| l.to_string());
        assert_eq!(line("ein Satz\r\nmehr").unwrap(), "ein Satz");
        assert_eq!(line(" mit Rand ").unwrap(), " mit Rand ");
        assert!(line(&"x".repeat(password::MAX_BYTES + 1)).is_err());
    }
}
