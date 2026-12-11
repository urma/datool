use crate::archive::{ArchiveEntrySource, ArchiveFormat};
use crate::hash::Hashes;
use anyhow::Result;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use unarc_rs::sevenz::sevenz_archive::SevenZArchive;
use unarc_rs::zip::zip_archive::ZipArchive;

/// A file discovered during a scan, with its content hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub hashes: Hashes,
    /// Present when `path` is the internal name of an entry in an archive.
    pub archive_source: Option<ArchiveEntrySource>,
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().starts_with('.'))
        .unwrap_or(false)
}

fn report_processed(file: &ScannedFile) {
    eprintln!(
        "PROCESS {} sha256={} md5={} crc32={:08x} size={}",
        file.path.display(),
        file.hashes.sha256,
        file.hashes.md5,
        file.hashes.crc32,
        file.hashes.size
    );
}

/// File-granularity progress display shown on interactive terminals, independent of `--verbose`.
pub struct ScanProgress {
    bar: Option<ProgressBar>,
}

impl ScanProgress {
    fn new() -> Self {
        if !std::io::stderr().is_terminal() {
            return Self { bar: None };
        }
        let bar = ProgressBar::new_spinner().with_style(
            ProgressStyle::with_template("{spinner:.cyan} Discovering files ({pos} found)")
                .expect("valid progress template"),
        );
        bar.enable_steady_tick(Duration::from_millis(120));
        Self { bar: Some(bar) }
    }

    #[cfg(test)]
    fn hidden_for_test() -> Self {
        Self {
            bar: Some(ProgressBar::hidden()),
        }
    }

    fn inc_discovered(&self) {
        if let Some(bar) = &self.bar {
            bar.inc(1);
        }
    }

    fn start_scanning(&self, total_files: u64) {
        if let Some(bar) = &self.bar {
            bar.set_length(total_files);
            bar.set_position(0);
            bar.set_style(
                ProgressStyle::with_template(
                    "{spinner:.cyan} [{elapsed_precise}] [{bar:30.cyan/blue}] {pos}/{len} files ({eta}) | {msg}",
                )
                .expect("valid progress template")
                .progress_chars("=> "),
            );
            bar.set_message(if total_files == 0 {
                "nothing to scan"
            } else {
                "starting"
            });
        }
    }

    fn advance_file(&self, message: impl Into<String>) {
        if let Some(bar) = &self.bar {
            bar.inc(1);
            bar.set_message(message.into());
        }
    }

    pub fn suspend<T>(&self, f: impl FnOnce() -> T) -> T {
        match &self.bar {
            Some(bar) => bar.suspend(f),
            None => f(),
        }
    }

    pub fn finish(&mut self) {
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        }
    }
}

impl Drop for ScanProgress {
    fn drop(&mut self) {
        self.finish();
    }
}

type MagicCookie = magic::Cookie<magic::cookie::Load>;

fn open_magic_cookie() -> Result<MagicCookie> {
    magic::Cookie::open(magic::cookie::Flags::MIME_TYPE)?
        .load(&magic::cookie::DatabasePaths::default())
        .map_err(|e| anyhow::anyhow!("Failed to initialize magic: {}", e))
}

fn scanned_archive_entry(
    archive_path: &Path,
    format: ArchiveFormat,
    entry_name: String,
    data: &[u8],
) -> ScannedFile {
    ScannedFile {
        path: PathBuf::from(&entry_name),
        hashes: Hashes::from_data(data),
        archive_source: Some(ArchiveEntrySource {
            path: archive_path.to_path_buf(),
            format,
            entry_name,
        }),
    }
}

fn discover_files(root: &Path, progress: &ScanProgress) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.into_path();
        if is_hidden(&path) {
            continue;
        }
        progress.inc_discovered();
        paths.push(path);
    }
    Ok(paths)
}

fn scan_file(path: &Path, cookie: &MagicCookie) -> Result<Vec<ScannedFile>> {
    let mime_type = cookie
        .file(path)
        .map_err(|e| anyhow::anyhow!("Magic error: {}", e))?;
    let archive_format = ArchiveFormat::from_mime(&mime_type);
    match archive_format {
        Some(ArchiveFormat::Zip) => {
            let file = std::fs::File::open(path)?;
            let mut archive = ZipArchive::new(file)?;
            let mut entries = Vec::new();
            while let Some(header) = archive.get_next_entry()? {
                if header.is_directory {
                    continue;
                }
                let data = archive.read(&header)?;
                entries.push(scanned_archive_entry(
                    path,
                    ArchiveFormat::Zip,
                    header.name,
                    &data,
                ));
            }
            Ok(entries)
        }
        Some(ArchiveFormat::SevenZ) => {
            let file = std::fs::File::open(path)?;
            let mut archive = SevenZArchive::new(file)?;
            let mut entries = Vec::new();
            while let Some(header) = archive.get_next_entry()? {
                if header.is_directory {
                    continue;
                }
                let data = archive.read(&header)?;
                entries.push(scanned_archive_entry(
                    path,
                    ArchiveFormat::SevenZ,
                    header.name,
                    &data,
                ));
            }
            Ok(entries)
        }
        None => Ok(vec![ScannedFile {
            path: path.to_path_buf(),
            hashes: Hashes::compute(path)?,
            archive_source: None,
        }]),
    }
}

fn scan_paths_streaming<F>(
    paths: &[PathBuf],
    verbose: bool,
    progress: &mut ScanProgress,
    mut on_file: F,
) -> Result<usize>
where
    F: FnMut(ScannedFile, &ScanProgress) -> Result<()>,
{
    progress.start_scanning(paths.len() as u64);
    if paths.is_empty() {
        progress.finish();
        return Ok(0);
    }

    let mut scanned_entries = 0usize;
    let mut first_error: Option<anyhow::Error> = None;
    let cancelled = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<Result<(PathBuf, Vec<ScannedFile>)>>();

    std::thread::scope(|s| {
        s.spawn(|| {
            paths.par_iter().for_each_init(
                || open_magic_cookie().map_err(|e| e.to_string()),
                |cookie_res, path| {
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    let res = match cookie_res {
                        Ok(cookie) => {
                            scan_file(path, cookie).map(|entries| (path.clone(), entries))
                        }
                        Err(err) => Err(anyhow::anyhow!("{err}")),
                    };
                    if res.is_err() {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                    if tx.send(res).is_err() {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                },
            );
            drop(tx);
        });

        for msg in rx {
            match msg {
                Ok((path, entries)) => {
                    for scanned in entries {
                        scanned_entries += 1;
                        if verbose {
                            progress.suspend(|| report_processed(&scanned));
                        }
                        if let Err(err) = on_file(scanned, progress) {
                            cancelled.store(true, Ordering::Relaxed);
                            first_error = Some(err);
                            break;
                        }
                    }
                    if first_error.is_some() {
                        break;
                    }
                    progress.advance_file(path.display().to_string());
                }
                Err(err) => {
                    cancelled.store(true, Ordering::Relaxed);
                    first_error = Some(err);
                    break;
                }
            }
        }
    });

    progress.finish();
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(scanned_entries)
}

/// Recursively scan `root` and stream each hashed file or archive entry to `on_file`
/// as soon as its physical file finishes hashing. Returns total scanned entries.
pub fn scan_dir_streaming<F>(root: &Path, verbose: bool, on_file: F) -> Result<usize>
where
    F: FnMut(ScannedFile, &ScanProgress) -> Result<()>,
{
    let _ = open_magic_cookie()?;
    let mut progress = ScanProgress::new();
    let paths = discover_files(root, &progress)?;
    scan_paths_streaming(&paths, verbose, &mut progress, on_file)
}

/// Recursively scan `root` for files, computing hashes for each.
/// When `verbose` is true, each processed file is reported to stderr.
pub fn scan_dir(root: &Path, verbose: bool) -> Result<Vec<ScannedFile>> {
    let mut files = Vec::new();
    scan_dir_streaming(root, verbose, |file, _| {
        files.push(file);
        Ok(())
    })?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_current_directory_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"hello").unwrap();
        std::fs::write(dir.path().join("b.bin"), b"world").unwrap();

        let files = scan_dir(dir.path(), false).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.path.ends_with("a.bin")));
        assert!(files.iter().any(|f| f.path.ends_with("b.bin")));
    }

    #[test]
    fn scans_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let files = scan_dir(dir.path(), false).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn scans_zip_archive_entries() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let files = scan_dir(&root, false).unwrap();

        // Find the test.txt entry from the zip archive (virtual path)
        let zip_entry = files.iter().find(|f| {
            f.path.as_path() == Path::new("test.txt")
                && f.archive_source.as_ref().is_some_and(|source| {
                    source.format == ArchiveFormat::Zip && source.entry_name == "test.txt"
                })
        });
        assert!(zip_entry.is_some(), "ZIP archive entry not found");
    }

    #[test]
    fn scans_7z_archive_entries() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let files = scan_dir(&root, false).unwrap();

        // Both archives contain test.txt with the same content,
        // so at least two entries should have the virtual path "test.txt"
        let test_entries: Vec<_> = files
            .iter()
            .filter(|f| f.path.as_path() == Path::new("test.txt") && f.archive_source.is_some())
            .collect();
        assert!(
            test_entries.len() >= 2,
            "Expected entries from both archives, found {}",
            test_entries.len()
        );
    }

    #[test]
    fn computes_hashes_for_archive_entries() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let files = scan_dir(&root, false).unwrap();

        // "Hello, world!\n" content - compute expected hash from bytes
        let expected = Hashes::from_data(b"Hello, world!\n");
        let archive_entries: Vec<_> = files
            .iter()
            .filter(|f| f.path.as_path() == Path::new("test.txt"))
            .collect();
        assert!(!archive_entries.is_empty());
        for entry in archive_entries {
            assert_eq!(entry.hashes.sha256, expected.sha256);
            assert_eq!(entry.hashes.md5, expected.md5);
            assert_eq!(entry.hashes.crc32, expected.crc32);
            assert_eq!(entry.hashes.size, 14);
        }
    }

    #[test]
    fn progress_uses_file_granularity_and_total_file_count() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("multi.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::write::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("a.bin", options).unwrap();
            writer.write_all(b"alpha").unwrap();
            writer.start_file("b.bin", options).unwrap();
            writer.write_all(b"beta").unwrap();
            writer.finish().unwrap();
        }
        std::fs::write(dir.path().join("plain.bin"), b"gamma").unwrap();

        let mut progress = ScanProgress::hidden_for_test();
        let paths = discover_files(dir.path(), &progress).unwrap();
        assert_eq!(paths.len(), 2);

        let mut observed_lengths = Vec::new();
        let mut observed_entries = 0usize;
        let count = scan_paths_streaming(&paths, false, &mut progress, |_, prog| {
            observed_entries += 1;
            if let Some(bar) = &prog.bar {
                observed_lengths.push(bar.length());
                // Multi-entry zip increments once per file, so position never exceeds file count - 1
                // while callbacks are still running.
                assert!(bar.position() < 2);
            }
            Ok(())
        })
        .unwrap();

        assert_eq!(count, 3);
        assert_eq!(observed_entries, 3);
        assert_eq!(observed_lengths, vec![Some(2), Some(2), Some(2)]);
    }

    #[test]
    fn streaming_scan_stops_and_propagates_callback_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"one").unwrap();
        std::fs::write(dir.path().join("b.bin"), b"two").unwrap();
        std::fs::write(dir.path().join("c.bin"), b"three").unwrap();

        let mut calls = 0usize;
        let err = scan_dir_streaming(dir.path(), false, |_, _| {
            calls += 1;
            anyhow::bail!("stop early")
        })
        .unwrap_err();

        assert_eq!(calls, 1);
        assert!(err.to_string().contains("stop early"));
    }
}
