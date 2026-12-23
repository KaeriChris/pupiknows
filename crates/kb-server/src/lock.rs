//! Sperre auf das Datenverzeichnis: Nur ein Prozess arbeitet damit, also nie
//! der Server und das Einspielen eines Backups zugleich.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use crate::blobs::private_dir;

/// Belegt das Datenverzeichnis, bis das Ergebnis verworfen wird oder der
/// Prozess endet. Kann das Dateisystem keine Sperren, scheitert es ebenfalls.
pub fn take(data_dir: &Path) -> io::Result<File> {
    private_dir(data_dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data_dir.join("lock"))?;
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => io::Error::other(
            "Das Datenverzeichnis ist schon in Benutzung. Läuft die App noch? \
             Zuerst anhalten: docker compose stop",
        ),
        TryLockError::Error(e) => {
            io::Error::other(format!("Datenverzeichnis lässt sich nicht sperren: {e}"))
        }
    })?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let held = take(dir.path()).unwrap();
        assert!(take(dir.path()).is_err());
        drop(held);
        assert!(take(dir.path()).is_ok());
    }
}
