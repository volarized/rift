//! Persistent serials for analyzer builds in one Cargo output directory.

use std::io;
use std::path::Path;

pub(crate) fn next_build_revision(
    path: &Path,
    origin: impl FnOnce() -> io::Result<[u8; 8]>,
) -> io::Result<String> {
    let recorded = match std::fs::read_to_string(path) {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let parsed = recorded.as_deref().and_then(|value| {
        let (origin, serial) = value.trim().split_once('.')?;
        (origin.len() == 16
            && origin
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then(|| (origin.to_owned(), serial.parse::<u64>().ok()))
        .and_then(|(origin, serial)| serial.map(|serial| (origin, serial)))
    });
    let (origin, serial) = if let Some(recorded) = parsed {
        recorded
    } else {
        use std::fmt::Write as _;
        let mut encoded = String::with_capacity(16);
        for byte in origin()? {
            write!(encoded, "{byte:02x}").expect("writing a string");
        }
        (encoded, 0)
    };
    let serial = serial
        .checked_add(1)
        .ok_or_else(|| io::Error::other("analyzer build revision exhausted"))?;
    let revision = format!("{origin}.{serial}");
    std::fs::write(path, &revision)?;
    Ok(revision)
}

#[cfg(test)]
mod tests {
    use super::next_build_revision;

    #[test]
    fn builds_advance_one_serial_under_the_recorded_origin() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("revision");
        assert_eq!(
            next_build_revision(&path, || Ok([1; 8]))?,
            "0101010101010101.1"
        );
        assert_eq!(
            next_build_revision(&path, || panic!("the origin is recorded"))?,
            "0101010101010101.2"
        );
        Ok(())
    }

    #[test]
    fn malformed_records_start_a_fresh_origin() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("revision");
        std::fs::write(&path, "invalid")?;
        assert_eq!(
            next_build_revision(&path, || Ok([2; 8]))?,
            "0202020202020202.1"
        );
        Ok(())
    }

    #[test]
    fn exhausted_or_unreadable_records_refuse_the_build() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("revision");
        let record = format!("0101010101010101.{}", u64::MAX);
        std::fs::write(&path, &record)?;
        assert!(next_build_revision(&path, || panic!("recorded origin")).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, record);
        assert!(next_build_revision(root.path(), || Ok([3; 8])).is_err());
        assert!(next_build_revision(&root.path().join("missing/revision"), || Ok([4; 8])).is_err());
        assert!(
            next_build_revision(&root.path().join("absent"), || Err(std::io::Error::other(
                "entropy unavailable"
            )))
            .is_err()
        );
        Ok(())
    }
}
