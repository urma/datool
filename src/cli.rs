use crate::archive;
use crate::db;
use crate::dedupe;
use crate::matcher;
use crate::scanner;
use clap::{Parser, Subcommand, ValueEnum};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DbType {
    Nointro,
    Redump,
}

impl std::fmt::Display for DbType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DbType::Nointro => "nointro",
            DbType::Redump => "redump",
        })
    }
}

#[derive(Debug, Parser)]
#[command(name = "datool", version, about = "Manage ROM collections")]
pub struct Cli {
    /// Print information about each file processed (to stderr)
    #[arg(long, global = true)]
    pub verbose: bool,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Scan a directory for ROMs and match against known databases
    Scan {
        /// Directory to scan (defaults to current directory)
        #[arg(short, long)]
        path: Option<String>,
        /// Hash database file to match against
        #[arg(long)]
        db: String,
        /// Database source type (overrides filename-based inference)
        #[arg(long, value_enum)]
        db_type: Option<DbType>,
    },
    /// Detect duplicate ROMs
    Dedupe {
        /// Directory to scan (defaults to current directory)
        #[arg(short, long)]
        path: Option<String>,
    },
    /// Rename ROMs to canonical database names
    Rename {
        /// Directory to scan (defaults to current directory)
        #[arg(short, long)]
        path: Option<String>,
        /// Hash database file to match against
        #[arg(long)]
        db: String,
        /// Database source type (overrides filename-based inference)
        #[arg(long, value_enum)]
        db_type: Option<DbType>,
        /// Re-read archives after rewriting and verify ROM contents
        #[arg(long)]
        verify: bool,
    },
    /// Copy matched ROMs to a target library
    Copy {
        /// Source directory
        #[arg(short, long)]
        source: Option<String>,
        /// Destination directory
        #[arg(long)]
        path: Option<String>,
        /// Hash database file to match against
        #[arg(long)]
        db: String,
        /// Database source type (overrides filename-based inference)
        #[arg(long, value_enum)]
        db_type: Option<DbType>,
    },
}

fn format_db_summary(info: &db::DatabaseInfo) -> String {
    let system = info.system.as_deref().unwrap_or("unknown");
    format!(
        "DB {} ({}): {} games, {} roms",
        system, info.source, info.game_count, info.rom_count
    )
}

fn load_and_report_db(db: &str, db_type: Option<DbType>) -> anyhow::Result<db::DatabaseIndex> {
    let db_source = db_type.as_ref().map(|t| t.to_string());
    let index = db::load_db(Path::new(db), db_source.as_deref())?;
    eprintln!("{}", format_db_summary(index.info()));
    Ok(index)
}

impl Cli {
    pub fn run(&self) -> anyhow::Result<()> {
        match &self.command {
            Commands::Scan { path, db, db_type } => {
                let path = Path::new(path.as_deref().unwrap_or("."));
                let index = load_and_report_db(db, *db_type)?;
                let mut matched = 0usize;
                let scanned = scanner::scan_dir_streaming(path, self.verbose, |file, progress| {
                    if let Some(m) = matcher::match_file(&file, &index) {
                        matched += 1;
                        progress.suspend(|| {
                            println!("MATCH {} -> {}", m.scanned.path.display(), m.entry.title);
                        });
                    }
                    Ok(())
                })?;
                println!("scanned {} files, {} matched", scanned, matched);
            }
            Commands::Dedupe { path } => {
                let path = Path::new(path.as_deref().unwrap_or("."));
                let files = scanner::scan_dir(path, self.verbose)?;
                let groups = dedupe::find_duplicates(&files);
                for group in &groups {
                    println!(
                        "{}: {} files ({} bytes)",
                        group.sha256,
                        group.files.len(),
                        group.size
                    );
                    for file in &group.files {
                        println!("  {}", file.path.display());
                    }
                }
                println!("total duplicate groups: {}", groups.len());
            }
            Commands::Rename {
                path,
                db,
                db_type,
                verify,
            } => {
                let path = Path::new(path.as_deref().unwrap_or("."));
                let index = load_and_report_db(db, *db_type)?;
                scanner::scan_dir_streaming(path, self.verbose, |file, progress| {
                    let Some(m) = matcher::match_file(&file, &index) else {
                        return Ok(());
                    };
                    if let Some(source) = &m.scanned.archive_source {
                        archive::rename_archive_entry_with_log(
                            source,
                            &m.entry.title,
                            *verify,
                            &m.scanned.hashes,
                            |src, dst| {
                                progress.suspend(|| {
                                    eprintln!("VERIFIED {} -> {}", src.display(), dst.display());
                                });
                            },
                        )?;
                        return Ok(());
                    }

                    let source_path = m.scanned.path;
                    let dest = source_path
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join(&m.entry.title);
                    if source_path == dest {
                        return Ok(());
                    }
                    if dest.exists() {
                        anyhow::bail!("destination already exists, skipping: {}", dest.display());
                    }
                    std::fs::rename(&source_path, &dest)?;
                    Ok(())
                })?;
            }
            Commands::Copy {
                source,
                path,
                db,
                db_type,
            } => {
                let source = Path::new(source.as_deref().unwrap_or("."));
                let dest = Path::new(path.as_deref().unwrap_or("."));
                let index = load_and_report_db(db, *db_type)?;
                let mut dest_created = false;
                scanner::scan_dir_streaming(source, self.verbose, |file, _| {
                    let Some(m) = matcher::match_file(&file, &index) else {
                        return Ok(());
                    };
                    if !dest_created {
                        std::fs::create_dir_all(dest)?;
                        dest_created = true;
                    }
                    if let Some(source) = &m.scanned.archive_source {
                        archive::copy_archive_entry(source, &m.entry.title, dest)?;
                    } else {
                        let dest_path = dest.join(&m.entry.title);
                        std::fs::copy(&m.scanned.path, &dest_path)?;
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn db_is_required_for_matching_commands() {
        assert!(Cli::try_parse_from(["datool", "scan"]).is_err());
        assert!(Cli::try_parse_from(["datool", "rename"]).is_err());
        assert!(Cli::try_parse_from(["datool", "copy"]).is_err());

        assert!(Cli::try_parse_from(["datool", "scan", "--db", "nointro_test.dat"]).is_ok());
        assert!(Cli::try_parse_from(["datool", "rename", "--db", "nointro_test.dat"]).is_ok());
        assert!(Cli::try_parse_from(["datool", "copy", "--db", "nointro_test.dat"]).is_ok());
    }

    #[test]
    fn rename_accepts_verify_flag() {
        let cli = Cli::try_parse_from(["datool", "rename", "--db", "nointro_test.dat", "--verify"])
            .unwrap();
        assert!(matches!(cli.command, Commands::Rename { verify: true, .. }));
    }

    #[test]
    fn verbose_is_a_global_flag() {
        let cli = Cli::try_parse_from(["datool", "--verbose", "scan", "--db", "nointro_test.dat"])
            .unwrap();
        assert!(cli.verbose);

        let cli =
            Cli::try_parse_from(["datool", "dedupe", "--verbose", "--path", "/roms"]).unwrap();
        assert!(cli.verbose);
    }

    fn write_single_rom_nointro_dat(dir: &Path, rom_name: &str, data: &[u8]) -> std::path::PathBuf {
        let hashes = crate::hash::Hashes::from_data(data);
        let dat_path = dir.join("test_nointro.dat");
        let xml = format!(
            r#"<?xml version="1.0"?>
<datafile>
  <header><name>Test</name></header>
  <game name="Test">
    <rom name="{rom_name}" size="{size}" crc="{crc:08x}" md5="{md5}" sha256="{sha256}"/>
  </game>
</datafile>"#,
            rom_name = rom_name,
            size = hashes.size,
            crc = hashes.crc32,
            md5 = hashes.md5,
            sha256 = hashes.sha256,
        );
        std::fs::write(&dat_path, xml).unwrap();
        dat_path
    }

    #[test]
    fn rename_and_copy_match_and_operate_on_files() {
        let work = tempfile::tempdir().unwrap();
        let roms_dir = work.path().join("roms");
        let copy_dir = work.path().join("library");
        std::fs::create_dir_all(&roms_dir).unwrap();

        let rom_data = b"sample rom payload";
        std::fs::write(roms_dir.join("raw_dump.bin"), rom_data).unwrap();
        let dat_path = write_single_rom_nointro_dat(work.path(), "Canonical (USA).bin", rom_data);

        let copy_cli = Cli::try_parse_from([
            "datool",
            "copy",
            "--source",
            roms_dir.to_str().unwrap(),
            "--path",
            copy_dir.to_str().unwrap(),
            "--db",
            dat_path.to_str().unwrap(),
        ])
        .unwrap();
        copy_cli.run().unwrap();
        assert_eq!(
            std::fs::read(copy_dir.join("Canonical (USA).bin")).unwrap(),
            rom_data
        );

        let rename_cli = Cli::try_parse_from([
            "datool",
            "rename",
            "--path",
            roms_dir.to_str().unwrap(),
            "--db",
            dat_path.to_str().unwrap(),
        ])
        .unwrap();
        rename_cli.run().unwrap();
        assert!(!roms_dir.join("raw_dump.bin").exists());
        assert_eq!(
            std::fs::read(roms_dir.join("Canonical (USA).bin")).unwrap(),
            rom_data
        );
    }

    #[test]
    fn invalid_db_fails_before_scanning() {
        let missing_dir = tempfile::tempdir().unwrap();
        let bad_dat = missing_dir.path().join("ambiguous.xml");
        std::fs::write(&bad_dat, "<datafile/>").unwrap();

        let cli = Cli::try_parse_from([
            "datool",
            "scan",
            "--path",
            "/definitely/nonexistent/path",
            "--db",
            bad_dat.to_str().unwrap(),
        ])
        .unwrap();
        let err = cli.run().unwrap_err();
        assert!(err.to_string().contains("could not infer database type"));
    }

    #[test]
    fn formats_db_summary_with_and_without_system_name() {
        let named = db::DatabaseInfo {
            system: Some("Nintendo - Game Boy Advance".to_string()),
            source: "NoIntro".to_string(),
            game_count: 3500,
            rom_count: 3510,
        };
        assert_eq!(
            format_db_summary(&named),
            "DB Nintendo - Game Boy Advance (NoIntro): 3500 games, 3510 roms"
        );

        let unnamed = db::DatabaseInfo {
            system: None,
            source: "Redump".to_string(),
            game_count: 1,
            rom_count: 2,
        };
        assert_eq!(
            format_db_summary(&unnamed),
            "DB unknown (Redump): 1 games, 2 roms"
        );
    }

    #[test]
    fn copy_splits_multi_entry_archive_into_canonical_archives() {
        use std::io::Write;

        let work = tempfile::tempdir().unwrap();
        let src_dir = work.path().join("src");
        let dest_dir = work.path().join("dest");
        std::fs::create_dir_all(&src_dir).unwrap();

        let rom_a = b"rom a payload";
        let rom_b = b"rom b payload";
        let archive_path = src_dir.join("games.zip");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut writer = zip::write::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("raw_a.gba", options).unwrap();
            writer.write_all(rom_a).unwrap();
            writer.start_file("raw_b.gba", options).unwrap();
            writer.write_all(rom_b).unwrap();
            writer.start_file("unmatched.txt", options).unwrap();
            writer.write_all(b"ignore me").unwrap();
            writer.finish().unwrap();
        }

        let hashes_a = crate::hash::Hashes::from_data(rom_a);
        let hashes_b = crate::hash::Hashes::from_data(rom_b);
        let dat_path = work.path().join("gba_nointro.dat");
        std::fs::write(
            &dat_path,
            format!(
                r#"<?xml version="1.0"?>
<datafile>
  <header><name>Nintendo - Game Boy Advance</name></header>
  <game name="Game A">
    <rom name="game_a.gba" size="{}" crc="{:08x}" md5="{}" sha256="{}"/>
  </game>
  <game name="Game B">
    <rom name="game_b.gba" size="{}" crc="{:08x}" md5="{}" sha256="{}"/>
  </game>
</datafile>"#,
                hashes_a.size,
                hashes_a.crc32,
                hashes_a.md5,
                hashes_a.sha256,
                hashes_b.size,
                hashes_b.crc32,
                hashes_b.md5,
                hashes_b.sha256,
            ),
        )
        .unwrap();

        let cli = Cli::try_parse_from([
            "datool",
            "copy",
            "--source",
            src_dir.to_str().unwrap(),
            "--path",
            dest_dir.to_str().unwrap(),
            "--db",
            dat_path.to_str().unwrap(),
        ])
        .unwrap();
        cli.run().unwrap();

        let out_a = dest_dir.join("game_a.zip");
        let out_b = dest_dir.join("game_b.zip");
        assert!(out_a.exists());
        assert!(out_b.exists());
        assert!(!dest_dir.join("game_a.gba").exists());
        assert!(!dest_dir.join("game_b.gba").exists());
        assert_eq!(
            archive::read_archive_entry_data(&out_a, archive::ArchiveFormat::Zip, "game_a.gba")
                .unwrap(),
            rom_a
        );
        assert_eq!(
            archive::read_archive_entry_data(&out_b, archive::ArchiveFormat::Zip, "game_b.gba")
                .unwrap(),
            rom_b
        );
        assert!(
            archive::read_archive_entry_data(&out_a, archive::ArchiveFormat::Zip, "game_b.gba")
                .is_err()
        );
    }
}
