//! CLI handlers for `rustunes books` (`list`, `add`, `remove`, `clear`).

use anyhow::{Context, Result};
use idevice::provider::IdeviceProvider;
use music_protocol::books::{
    self, AudiobookChapter, AudiobookListEntry, BookEntry, BookSyncReport,
};
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;

#[derive(Serialize)]
struct BookRecord<'a> {
    persistent_id: &'a str,
    name: &'a str,
    artist: &'a str,
    extension: &'a str,
    mime_type: &'a str,
    path: &'a str,
}

impl<'a> From<&'a BookEntry> for BookRecord<'a> {
    fn from(b: &'a BookEntry) -> Self {
        Self {
            persistent_id: &b.persistent_id,
            name: &b.name,
            artist: &b.artist,
            extension: &b.extension,
            mime_type: &b.mime_type,
            path: &b.path,
        }
    }
}

#[derive(Serialize)]
struct BooksListOutput<'a> {
    count: usize,
    books: Vec<BookRecord<'a>>,
}

#[derive(Serialize)]
struct BooksSyncOutput<'a> {
    added: Vec<BookRecord<'a>>,
    removed_ids: &'a [String],
    total_books: usize,
}

pub async fn list(provider: &dyn IdeviceProvider, json: bool, out: &mut impl Write) -> Result<()> {
    let entries = books::list_books(provider).await?;
    if json {
        let payload = BooksListOutput {
            count: entries.len(),
            books: entries.iter().map(BookRecord::from).collect(),
        };
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }
    if entries.is_empty() {
        writeln!(out, "No USB-synced books found on the device.")?;
        return Ok(());
    }
    writeln!(out, "Books ({}):", entries.len())?;
    for entry in &entries {
        if entry.artist.is_empty() {
            writeln!(
                out,
                "  {}  [{}]  {}",
                entry.persistent_id, entry.extension, entry.name
            )?;
        } else {
            writeln!(
                out,
                "  {}  [{}]  {} — {}",
                entry.persistent_id, entry.extension, entry.name, entry.artist
            )?;
        }
    }
    Ok(())
}

pub async fn add(
    provider: &dyn IdeviceProvider,
    files: &[PathBuf],
    host_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let trace_dir = temp_trace_dir("add")?;
    let refs: Vec<&std::path::Path> = files.iter().map(PathBuf::as_path).collect();
    let res = books::add_books(provider, &refs, host_name, &trace_dir).await;
    let _ = std::fs::remove_dir_all(&trace_dir);
    let report = res?;
    write_sync_report(&report, json, out)
}

pub async fn list_audiobooks(
    provider: &dyn IdeviceProvider,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let entries = books::list_audiobooks(provider).await?;
    if json {
        #[derive(Serialize)]
        struct EntryOut<'a> {
            pid: i64,
            title: &'a str,
            artist: &'a str,
            album: &'a str,
            track_number: u32,
            total_time_ms: u64,
            file_size: u64,
            location: &'a str,
        }
        #[derive(Serialize)]
        struct ListOut<'a> {
            count: usize,
            audiobooks: Vec<EntryOut<'a>>,
        }
        let payload = ListOut {
            count: entries.len(),
            audiobooks: entries
                .iter()
                .map(|e: &AudiobookListEntry| EntryOut {
                    pid: e.pid,
                    title: &e.title,
                    artist: &e.artist,
                    album: &e.album,
                    track_number: e.track_number,
                    total_time_ms: e.total_time_ms,
                    file_size: e.file_size,
                    location: &e.location,
                })
                .collect(),
        };
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }
    if entries.is_empty() {
        writeln!(out, "No audiobooks found on the device.")?;
        return Ok(());
    }
    writeln!(out, "Audiobooks ({}):", entries.len())?;
    for e in &entries {
        writeln!(
            out,
            "  {}  [#{}]  {} — {} ({})",
            e.pid, e.track_number, e.album, e.title, e.artist
        )?;
    }
    Ok(())
}

pub async fn add_audiobook(
    provider: &dyn IdeviceProvider,
    files: &[PathBuf],
    album: Option<&str>,
    artist: Option<&str>,
    host_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let trace_dir = temp_trace_dir("audiobook")?;
    let refs: Vec<&std::path::Path> = files.iter().map(PathBuf::as_path).collect();
    let res = books::add_audiobooks(provider, &refs, album, artist, host_name, &trace_dir).await;
    let _ = std::fs::remove_dir_all(&trace_dir);
    let report = res?;
    if json {
        #[derive(Serialize)]
        struct ChapterOut<'a> {
            pid: i64,
            title: &'a str,
            artist: &'a str,
            album: &'a str,
            track_number: u32,
            ext: &'a str,
        }
        #[derive(Serialize)]
        struct Out<'a> {
            added_count: usize,
            chapters: Vec<ChapterOut<'a>>,
        }
        let payload = Out {
            added_count: report.added.len(),
            chapters: report
                .added
                .iter()
                .map(|c: &AudiobookChapter| ChapterOut {
                    pid: c.pid,
                    title: &c.title,
                    artist: &c.artist,
                    album: &c.album,
                    track_number: c.track_number,
                    ext: &c.ext,
                })
                .collect(),
        };
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(out, "Added {} audiobook chapter(s):", report.added.len())?;
    for ch in &report.added {
        writeln!(
            out,
            "  {}  [{}]  {} — {} ({})",
            ch.pid, ch.ext, ch.album, ch.title, ch.artist
        )?;
    }
    Ok(())
}

pub async fn remove_audiobook(
    provider: &dyn IdeviceProvider,
    pids: &[i64],
    host_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let trace_dir = temp_trace_dir("remove-audiobook")?;
    let res = books::remove_audiobooks(provider, pids, host_name, &trace_dir).await;
    let _ = std::fs::remove_dir_all(&trace_dir);
    let removed = res?;
    if json {
        #[derive(Serialize)]
        struct Out<'a> {
            removed_pids: &'a [i64],
        }
        serde_json::to_writer_pretty(
            &mut *out,
            &Out {
                removed_pids: &removed,
            },
        )?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(out, "Removed {} audiobook chapter(s):", removed.len())?;
    for pid in &removed {
        writeln!(out, "  {pid}")?;
    }
    Ok(())
}

pub async fn remove(
    provider: &dyn IdeviceProvider,
    uuids: &[String],
    host_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let trace_dir = temp_trace_dir("remove")?;
    let res = books::remove_books(provider, uuids, host_name, &trace_dir).await;
    let _ = std::fs::remove_dir_all(&trace_dir);
    let report = res?;
    write_sync_report(&report, json, out)
}

pub async fn clear(
    provider: &dyn IdeviceProvider,
    host_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let trace_dir = temp_trace_dir("clear")?;
    let res = books::clear_books(provider, host_name, &trace_dir).await;
    let _ = std::fs::remove_dir_all(&trace_dir);
    let report = res?;
    write_sync_report(&report, json, out)
}

fn write_sync_report(report: &BookSyncReport, json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        let payload = BooksSyncOutput {
            added: report.added.iter().map(BookRecord::from).collect(),
            removed_ids: &report.removed_ids,
            total_books: report.total_books,
        };
        serde_json::to_writer_pretty(&mut *out, &payload)?;
        writeln!(out)?;
        return Ok(());
    }
    if !report.added.is_empty() {
        writeln!(out, "Added {} book(s):", report.added.len())?;
        for b in &report.added {
            writeln!(out, "  {}  [{}]  {}", b.persistent_id, b.extension, b.name)?;
        }
    }
    if !report.removed_ids.is_empty() {
        writeln!(out, "Removed {} book(s):", report.removed_ids.len())?;
        for id in &report.removed_ids {
            writeln!(out, "  {id}")?;
        }
    }
    if report.added.is_empty() && report.removed_ids.is_empty() {
        writeln!(out, "No book changes needed.")?;
    }
    writeln!(
        out,
        "Total USB-synced books on device: {}",
        report.total_books
    )?;
    Ok(())
}

fn temp_trace_dir(op: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "rustunes-books-{op}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("reading system clock")?
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}
