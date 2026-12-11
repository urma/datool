use crate::db::DatabaseEntry;
use crate::scanner::ScannedFile;

/// A scanned file paired with the database entry it matched (if any).
#[derive(Debug, Clone)]
pub struct Match {
    pub scanned: ScannedFile,
    pub entry: DatabaseEntry,
}

/// Match a single scanned file against a database index by SHA-256 (primary),
/// falling back to MD5/CRC-32 keys where the entry provides them.
pub fn match_file(file: &ScannedFile, index: &crate::db::DatabaseIndex) -> Option<Match> {
    let entry = index
        .lookup_sha256(&file.hashes.sha256)
        .or_else(|| index.lookup_md5(&file.hashes.md5))
        .or_else(|| index.lookup_crc32(file.hashes.crc32))?;
    Some(Match {
        scanned: file.clone(),
        entry: entry.clone(),
    })
}

#[cfg(test)]
mod tests {
    use crate::hash::Hashes;

    #[test]
    fn hashes_field_is_accessible() {
        let h: Hashes = Hashes {
            sha256: "abc".to_string(),
            md5: "def".to_string(),
            crc32: 1,
            size: 3,
        };
        assert_eq!(h.sha256, "abc");
    }

    #[test]
    fn match_file_finds_matching_entry() {
        let data = b"abc";
        let hashes = Hashes::from_data(data);
        let entry = crate::db::DatabaseEntry::new(
            &hashes.sha256,
            &hashes.md5,
            hashes.crc32,
            hashes.size,
            "Test (U).bin",
            "NoIntro",
        );
        let index = crate::db::DatabaseIndex::from_entries(vec![entry]);
        let scanned = crate::scanner::ScannedFile {
            path: std::path::PathBuf::from("rom.bin"),
            hashes,
            archive_source: None,
        };

        let matched = super::match_file(&scanned, &index).expect("should match");
        assert_eq!(matched.entry.title, "Test (U).bin");
    }
}
