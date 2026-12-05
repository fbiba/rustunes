//! Live `com.apple.atc` + AFC session for the `Book` dataclass (EPUB & PDF).

use super::epub::{self, ParsedEpub};
use super::pdf::{self, ParsedPdf};
use super::plist_catalog::{
    BookEntry, BookFormat, encode_books_plist_xml, new_uppercase_uuid_v4, parse_books_plist,
};
use crate::catalogue::identity;
use crate::protocol::{afc as afc_proto, framing::Atc, signing};
use anyhow::{Context, Result, bail, ensure};
use idevice::{
    IdeviceService,
    afc::{AfcClient, errors::AfcError, opcode::AfcFopenMode},
    provider::IdeviceProvider,
};
use plist::{Dictionary, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const SESSION_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_PLIST_READ: usize = 32 * 1024 * 1024;
const BOOKS_PLIST_PATH: &str = "/Books/Books.plist";
const SYNC_BOOKS_PLIST_PATH: &str = "/Books/Sync/Books.plist";
const ITUNES_PREFS_PATH: &str = "/iTunes_Control/iTunes/iTunesPrefs";

enum PendingAsset {
    Epub(ParsedEpub),
    Pdf(ParsedPdf),
}

impl PendingAsset {
    fn format(&self) -> BookFormat {
        match self {
            Self::Epub(_) => BookFormat::Epub,
            Self::Pdf(_) => BookFormat::Pdf,
        }
    }
}

/// Summary of a completed `Book` sync operation.
#[derive(Clone, Debug)]
pub struct BookSyncReport {
    pub added: Vec<BookEntry>,
    pub removed_ids: Vec<String>,
    pub total_books: usize,
}

/// Read the current USB-synced books from `/Books/Books.plist` via AFC.
pub async fn list_books(provider: &dyn IdeviceProvider) -> Result<Vec<BookEntry>> {
    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC to list books")?;
    read_books_plist_if_present(&mut afc).await
}

/// Add one or more `.epub` / `.pdf` files to the device's Apple Books library.
pub async fn add_books(
    provider: &dyn IdeviceProvider,
    files: &[&Path],
    host_name: &str,
    trace_dir: &Path,
) -> Result<BookSyncReport> {
    ensure!(!files.is_empty(), "no book files provided");
    validate_host_name(host_name)?;

    let mut prepared: Vec<(BookEntry, PendingAsset)> = Vec::with_capacity(files.len());
    for &path in files {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .and_then(BookFormat::from_extension)
            .with_context(|| format!("unsupported book extension: {}", path.display()))?;
        let sort_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("book")
            .to_string();
        let uuid = new_uppercase_uuid_v4()?;
        let (entry, asset) = match ext {
            BookFormat::Epub => {
                let parsed = epub::read_epub(path)?;
                let entry = BookEntry::new(
                    uuid,
                    BookFormat::Epub,
                    parsed.title.clone(),
                    parsed.author.clone(),
                    sort_name,
                );
                (entry, PendingAsset::Epub(parsed))
            }
            BookFormat::Pdf => {
                let parsed = pdf::read_pdf(path)?;
                let entry = BookEntry::new(
                    uuid,
                    BookFormat::Pdf,
                    parsed.title.clone(),
                    parsed.author.clone(),
                    sort_name,
                );
                (entry, PendingAsset::Pdf(parsed))
            }
        };
        prepared.push((entry, asset));
    }

    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC for book sync")?;
    let mut entries = read_books_plist_if_present(&mut afc).await?;
    let mut pending_map: HashMap<String, PendingAsset> = HashMap::new();
    let mut added = Vec::with_capacity(prepared.len());
    for (entry, asset) in prepared {
        pending_map.insert(entry.persistent_id.clone(), asset);
        added.push(entry.clone());
        entries.push(entry);
    }

    run_book_sync_session(
        provider,
        &mut afc,
        &entries,
        &mut pending_map,
        host_name,
        trace_dir,
    )
    .await?;

    Ok(BookSyncReport {
        added,
        removed_ids: Vec::new(),
        total_books: entries.len(),
    })
}

/// Remove specific books by their `Persistent ID` UUID (case-insensitive).
pub async fn remove_books(
    provider: &dyn IdeviceProvider,
    uuids: &[String],
    host_name: &str,
    trace_dir: &Path,
) -> Result<BookSyncReport> {
    ensure!(!uuids.is_empty(), "no book UUIDs provided for removal");
    validate_host_name(host_name)?;

    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC for book removal")?;
    let existing = read_books_plist_if_present(&mut afc).await?;

    let targets: BTreeSet<String> = uuids.iter().map(|u| u.to_ascii_uppercase()).collect();
    let mut removed_ids = Vec::new();
    let mut remaining = Vec::new();
    for entry in existing {
        if targets.contains(&entry.persistent_id.to_ascii_uppercase()) {
            removed_ids.push(entry.persistent_id);
        } else {
            remaining.push(entry);
        }
    }
    ensure!(
        !removed_ids.is_empty(),
        "none of the requested book UUIDs were found on the device"
    );

    let mut empty_assets = HashMap::new();
    run_book_sync_session(
        provider,
        &mut afc,
        &remaining,
        &mut empty_assets,
        host_name,
        trace_dir,
    )
    .await?;

    Ok(BookSyncReport {
        added: Vec::new(),
        removed_ids,
        total_books: remaining.len(),
    })
}

/// Remove all USB-synced books from the device by syncing an empty `Books` list.
pub async fn clear_books(
    provider: &dyn IdeviceProvider,
    host_name: &str,
    trace_dir: &Path,
) -> Result<BookSyncReport> {
    validate_host_name(host_name)?;

    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC for book clear")?;
    let existing = read_books_plist_if_present(&mut afc).await?;
    let removed_ids: Vec<String> = existing.iter().map(|e| e.persistent_id.clone()).collect();
    if removed_ids.is_empty() {
        return Ok(BookSyncReport {
            added: Vec::new(),
            removed_ids,
            total_books: 0,
        });
    }

    let mut empty_assets = HashMap::new();
    run_book_sync_session(
        provider,
        &mut afc,
        &[],
        &mut empty_assets,
        host_name,
        trace_dir,
    )
    .await?;

    Ok(BookSyncReport {
        added: Vec::new(),
        removed_ids,
        total_books: 0,
    })
}

async fn run_book_sync_session(
    provider: &dyn IdeviceProvider,
    afc: &mut AfcClient,
    desired_books: &[BookEntry],
    pending_assets: &mut HashMap<String, PendingAsset>,
    host_name: &str,
    trace_dir: &Path,
) -> Result<()> {
    let deadline = Instant::now() + SESSION_TIMEOUT;
    let library_id = read_library_id_or_default(afc).await;
    ensure_book_directories(afc).await?;

    let mut atc = timeout_at(deadline, Atc::connect(provider))
        .await
        .context("timed out connecting to com.apple.atc")?
        .context("connecting to com.apple.atc")?;
    let mut seq = 0usize;

    // 1. PowerAssertion(true), Capabilities, RequestingSync, Ping
    send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(0.into())),
            ("Command", Value::String("PowerAssertion".into())),
            ("Params", dict([("Enabled", Value::Boolean(true))])),
        ]),
    )
    .await?;

    send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(0.into())),
            ("Command", Value::String("Capabilities".into())),
            (
                "Params",
                dict([("LibraryID", Value::String(library_id.clone()))]),
            ),
        ]),
    )
    .await?;

    send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(1.into())),
            ("Command", Value::String("RequestingSync".into())),
            (
                "Params",
                dict([
                    (
                        "Dataclasses",
                        Value::Array(vec![
                            Value::String("Book".into()),
                            Value::String("Keybag".into()),
                        ]),
                    ),
                    (
                        "DataclassAnchors",
                        dict([("Book", Value::String("0".into()))]),
                    ),
                    (
                        "HostInfo",
                        dict([
                            ("SyncHostName", Value::String(host_name.into())),
                            ("Version", Value::String("n/a".into())),
                            ("LibraryID", Value::String(library_id)),
                            ("Wakeable", Value::Integer(0.into())),
                            ("Grappa", Value::Data(signing::HOST_REQUEST.to_vec())),
                        ]),
                    ),
                ]),
            ),
        ]),
    )
    .await?;

    send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(1.into())),
            ("Command", Value::String("Ping".into())),
        ]),
    )
    .await?;

    // 2. Wait for ReadyForSync
    loop {
        let msg = recv_atc_plist(&mut atc, deadline).await?;
        let cmd = command_name(&msg);
        match cmd.as_deref() {
            Some("ReadyForSync") => break,
            Some("SyncFailed") => {
                bail!("device rejected Book sync with SyncFailed: {msg:?}");
            }
            Some("ConnectionInvalid") => {
                bail!("device closed Book sync with ConnectionInvalid before ReadyForSync");
            }
            Some("Ping") => {
                send_atc(
                    &mut atc,
                    &mut seq,
                    trace_dir,
                    deadline,
                    dict([
                        ("Session", Value::Integer(1.into())),
                        ("Command", Value::String("Pong".into())),
                    ]),
                )
                .await?;
            }
            _ => {}
        }
    }

    // 3. Write /Books/Sync/Books.plist via AFC
    let sync_xml = encode_books_plist_xml(desired_books)?;
    remove_if_exists(afc, SYNC_BOOKS_PLIST_PATH).await?;
    write_afc_file(afc, SYNC_BOOKS_PLIST_PATH, &sync_xml).await?;

    // 4. Send FinishedSyncingMetadata
    send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(1.into())),
            ("Command", Value::String("FinishedSyncingMetadata".into())),
            (
                "Params",
                dict([
                    (
                        "DataclassAnchors",
                        dict([("Book", Value::String("1".into()))]),
                    ),
                    (
                        "SyncTypes",
                        dict([
                            ("Book", Value::String("1".into())),
                            ("Keybag", Value::String("1".into())),
                        ]),
                    ),
                ]),
            ),
        ]),
    )
    .await?;

    // 5. Handle AssetManifest (if adding) and wait for SyncFinished
    loop {
        let msg = recv_atc_plist(&mut atc, deadline).await?;
        match command_name(&msg).as_deref() {
            Some("SyncFinished") => break,
            Some("AssetManifest") => {
                let requested_ids = extract_book_asset_ids(&msg);
                if !requested_ids.is_empty() {
                    send_atc(
                        &mut atc,
                        &mut seq,
                        trace_dir,
                        deadline,
                        dict([
                            ("Session", Value::Integer(1.into())),
                            ("Command", Value::String("SyncStatus".into())),
                            (
                                "Params",
                                dict([(
                                    "StatusMessage",
                                    Value::String("Syncing\nPreparing to copy items".into()),
                                )]),
                            ),
                        ]),
                    )
                    .await?;
                }
                for asset_id in requested_ids {
                    let asset = pending_assets.remove(&asset_id).with_context(|| {
                        format!("device requested unexpected Book AssetID {asset_id}")
                    })?;
                    send_file_progress(&mut atc, &mut seq, trace_dir, deadline, &asset_id, 0.0)
                        .await?;
                    let ext = asset.format().extension();
                    upload_book_asset(afc, &asset_id, asset).await?;
                    send_file_progress(&mut atc, &mut seq, trace_dir, deadline, &asset_id, 1.0)
                        .await?;
                    send_atc(
                        &mut atc,
                        &mut seq,
                        trace_dir,
                        deadline,
                        dict([
                            ("Session", Value::Integer(1.into())),
                            ("Command", Value::String("FileComplete".into())),
                            (
                                "Params",
                                dict([
                                    ("AssetID", Value::String(asset_id.clone())),
                                    (
                                        "AssetPath",
                                        Value::String(format!("Books/{asset_id}.{ext}")),
                                    ),
                                    ("Dataclass", Value::String("Book".into())),
                                ]),
                            ),
                        ]),
                    )
                    .await?;
                }
            }
            Some("SyncFailed") => {
                bail!("Book sync failed on device: {msg:?}");
            }
            Some("ConnectionInvalid") => {
                bail!("device terminated Book sync unexpectedly with ConnectionInvalid");
            }
            _ => {}
        }
    }

    // 6. Close session cleanly
    let _ = send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(1.into())),
            ("Command", Value::String("PowerAssertion".into())),
            ("Params", dict([("Enabled", Value::Boolean(false))])),
        ]),
    )
    .await;
    let _ = send_atc(
        &mut atc,
        &mut seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(1.into())),
            ("Command", Value::String("ConnectionInvalid".into())),
        ]),
    )
    .await;

    Ok(())
}

async fn send_file_progress(
    atc: &mut Atc,
    seq: &mut usize,
    trace_dir: &Path,
    deadline: Instant,
    asset_id: &str,
    progress: f64,
) -> Result<()> {
    send_atc(
        atc,
        seq,
        trace_dir,
        deadline,
        dict([
            ("Session", Value::Integer(1.into())),
            ("Command", Value::String("FileProgress".into())),
            (
                "Params",
                dict([
                    ("OverallProgress", Value::Real(progress)),
                    ("AssetProgress", Value::Real(progress)),
                    ("AssetID", Value::String(asset_id.into())),
                    ("Dataclass", Value::String("Book".into())),
                ]),
            ),
        ]),
    )
    .await
}

async fn upload_book_asset(afc: &mut AfcClient, asset_id: &str, asset: PendingAsset) -> Result<()> {
    match asset {
        PendingAsset::Epub(epub) => {
            let root = format!("/Airlock/Book/{asset_id}");
            remove_if_exists(afc, &root).await?;
            ensure_dir(afc, &root).await?;
            let mut created_dirs: BTreeSet<String> = BTreeSet::new();
            for entry in &epub.entries {
                if let Some((parent, _)) = entry.rel_path.rsplit_once('/') {
                    let mut cur = root.clone();
                    for seg in parent.split('/') {
                        cur.push('/');
                        cur.push_str(seg);
                        if created_dirs.insert(cur.clone()) {
                            ensure_dir(afc, &cur).await?;
                        }
                    }
                }
                let dest = format!("{root}/{}", entry.rel_path);
                write_afc_file(afc, &dest, &entry.data).await?;
            }
        }
        PendingAsset::Pdf(pdf) => {
            let dest = format!("/Airlock/Book/{asset_id}");
            remove_if_exists(afc, &dest).await?;
            write_afc_file(afc, &dest, &pdf.bytes).await?;
        }
    }
    Ok(())
}

async fn read_books_plist_if_present(afc: &mut AfcClient) -> Result<Vec<BookEntry>> {
    match read_afc_file_if_present(afc, BOOKS_PLIST_PATH, MAX_PLIST_READ).await? {
        Some(bytes) if !bytes.is_empty() => parse_books_plist(&bytes),
        _ => Ok(Vec::new()),
    }
}

pub(crate) async fn read_library_id_or_default(afc: &mut AfcClient) -> String {
    if let Ok(Some(bytes)) = read_afc_file_if_present(afc, ITUNES_PREFS_PATH, 64 * 1024).await
        && let Ok(id) = identity::parse(&bytes)
    {
        return id.library_id().to_string();
    }
    "0000000000000001".to_string()
}

async fn ensure_book_directories(afc: &mut AfcClient) -> Result<()> {
    for dir in ["/Airlock", "/Airlock/Book", "/Books", "/Books/Sync"] {
        ensure_dir(afc, dir).await?;
    }
    Ok(())
}

pub(crate) async fn ensure_dir(afc: &mut AfcClient, path: &str) -> Result<()> {
    match afc.mk_dir(path).await {
        Ok(()) => Ok(()),
        Err(idevice::IdeviceError::Afc(AfcError::ObjectExists)) => Ok(()),
        Err(e) => {
            // Some iOS versions return Success or DirNotEmpty/ObjectExists; verify via get_file_info
            if afc.get_file_info(path).await.is_ok() {
                Ok(())
            } else {
                Err(e).with_context(|| format!("creating AFC directory {path}"))
            }
        }
    }
}

pub(crate) async fn remove_if_exists(afc: &mut AfcClient, path: &str) -> Result<()> {
    match afc.get_file_info(path).await {
        Ok(_) => afc
            .remove_all(path)
            .await
            .with_context(|| format!("removing existing AFC path {path}")),
        Err(idevice::IdeviceError::Afc(AfcError::ObjectNotFound)) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("checking AFC path {path}")),
    }
}

pub(crate) async fn read_afc_file_if_present(
    afc: &mut AfcClient,
    path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let info = match afc.get_file_info(path).await {
        Ok(info) => info,
        Err(idevice::IdeviceError::Afc(AfcError::ObjectNotFound)) => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat AFC file {path}")),
    };
    ensure!(
        info.size <= max_bytes,
        "AFC file {path} ({} bytes) exceeds limit ({max_bytes})",
        info.size
    );
    let mut fd = afc
        .open(path, AfcFopenMode::RdOnly)
        .await
        .with_context(|| format!("opening AFC file {path}"))?;
    let res = fd.read_entire().await;
    let _ = fd.close().await;
    let bytes = res.with_context(|| format!("reading AFC file {path}"))?;
    Ok(Some(bytes))
}

pub(crate) async fn write_afc_file(afc: &mut AfcClient, path: &str, data: &[u8]) -> Result<()> {
    let mut fd = afc
        .open(path, AfcFopenMode::Rw)
        .await
        .with_context(|| format!("opening AFC file {path} for writing"))?;
    let res = fd.write_entire(data).await;
    let close_res = fd.close().await;
    res.with_context(|| format!("writing AFC file {path}"))?;
    close_res.with_context(|| format!("closing AFC file {path}"))?;
    Ok(())
}

pub(crate) async fn send_atc(
    atc: &mut Atc,
    seq: &mut usize,
    trace_dir: &Path,
    deadline: Instant,
    value: Value,
) -> Result<()> {
    *seq += 1;
    timeout_at(deadline, atc.send_plist(&value, trace_dir, *seq))
        .await
        .context("timed out sending ATC plist")?
}

pub(crate) async fn recv_atc_plist(atc: &mut Atc, deadline: Instant) -> Result<Value> {
    let frame = timeout_at(deadline, atc.read_frame())
        .await
        .context("timed out waiting for ATC frame")??;
    ensure!(frame.len() > 4, "received truncated ATC frame");
    plist::from_bytes::<Value>(&frame[4..]).context("decoding incoming ATC plist")
}

pub(crate) fn command_name(value: &Value) -> Option<String> {
    value
        .as_dictionary()
        .and_then(|d| d.get("Command"))
        .and_then(|v| v.as_string())
        .map(ToString::to_string)
}

fn extract_book_asset_ids(value: &Value) -> Vec<String> {
    let Some(arr) = value
        .as_dictionary()
        .and_then(|d| d.get("Params"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("AssetManifest"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("Book"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            item.as_dictionary()
                .and_then(|d| d.get("AssetID"))
                .and_then(|v| v.as_string())
                .map(ToString::to_string)
        })
        .collect()
}

pub(crate) fn dict<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let mut map = Dictionary::new();
    for (k, v) in entries {
        map.insert(k.to_string(), v);
    }
    Value::Dictionary(map)
}

pub(crate) fn validate_host_name(host_name: &str) -> Result<()> {
    ensure!(
        !host_name.trim().is_empty()
            && host_name.len() <= 1024
            && !host_name.chars().any(char::is_control),
        "host name must contain 1..=1024 bytes of non-control text"
    );
    Ok(())
}
