//! Audiobook (`.m4b` / `.m4a` / `.mp3`) USB/Wi-Fi sync via the `Media` ATC dataclass
//! with `is_audio_book: true` and Grappa `.cig` operation signing.

use super::session::{
    command_name, dict, ensure_dir, read_afc_file_if_present, read_library_id_or_default,
    recv_atc_plist, remove_if_exists, send_atc, validate_host_name, write_afc_file,
};
use crate::protocol::{afc as afc_proto, framing::Atc, signing};
use anyhow::{Context, Result, bail, ensure};
use idevice::{IdeviceService, provider::IdeviceProvider};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::Accessor;
use plist::{Date, Dictionary, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime};
use tokio::time::{Instant, timeout_at};

const SESSION_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
pub struct AudiobookChapter {
    pub pid: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub track_number: u32,
    pub total_time_ms: u64,
    pub sample_rate: f64,
    pub bit_rate: u32,
    pub audio_format: u64,
    pub ext: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct AudiobookSyncReport {
    pub added: Vec<AudiobookChapter>,
}

/// An audiobook chapter currently registered in `MediaLibrary.sqlitedb`.
#[derive(Clone, Debug)]
pub struct AudiobookListEntry {
    pub pid: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_number: u32,
    pub total_time_ms: u64,
    pub file_size: u64,
    pub location: String,
}

/// List audiobooks (`media_type = 4`) currently on the device by reading
/// `/iTunes_Control/iTunes/MediaLibrary.sqlitedb` over AFC.
pub async fn list_audiobooks(provider: &dyn IdeviceProvider) -> Result<Vec<AudiobookListEntry>> {
    const MAX_DB_BYTES: usize = 128 * 1024 * 1024;
    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC to list audiobooks")?;
    let Some(db_bytes) = read_afc_file_if_present(
        &mut afc,
        "/iTunes_Control/iTunes/MediaLibrary.sqlitedb",
        MAX_DB_BYTES,
    )
    .await?
    else {
        return Ok(Vec::new());
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "rustunes-audiobooks-list-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir)?;
    let db_path = tmp_dir.join("MediaLibrary.sqlitedb");
    std::fs::write(&db_path, &db_bytes)?;

    for suffix in ["-wal", "-shm"] {
        let remote = format!("/iTunes_Control/iTunes/MediaLibrary.sqlitedb{suffix}");
        if let Ok(Some(extra)) = read_afc_file_if_present(&mut afc, &remote, MAX_DB_BYTES).await {
            let _ = std::fs::write(
                tmp_dir.join(format!("MediaLibrary.sqlitedb{suffix}")),
                extra,
            );
        }
    }

    let res = query_audiobooks_sqlite(&db_path);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    res
}

fn query_audiobooks_sqlite(db_path: &Path) -> Result<Vec<AudiobookListEntry>> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("opening copied MediaLibrary.sqlitedb")?;
    let mut stmt = conn.prepare(
        "SELECT COALESCE(NULLIF(s.sync_id, 0), i.item_pid),
                COALESCE(e.title, ''),
                COALESCE(ia.item_artist, ''),
                COALESCE(al.album, ''),
                COALESCE(i.track_number, 0),
                CAST(COALESCE(e.total_time_ms, 0) AS INTEGER),
                COALESCE(e.file_size, 0),
                COALESCE(e.location, '')
         FROM item i
         JOIN item_store s USING(item_pid)
         JOIN item_extra e USING(item_pid)
         LEFT JOIN item_artist ia USING(item_artist_pid)
         LEFT JOIN album al USING(album_pid)
         WHERE i.media_type = 2
         ORDER BY COALESCE(al.album, ''), COALESCE(i.track_number, 0), COALESCE(e.title, '')",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(AudiobookListEntry {
            pid: row.get(0)?,
            title: row.get(1)?,
            artist: row.get(2)?,
            album: row.get(3)?,
            track_number: row.get::<_, i64>(4)?.max(0) as u32,
            total_time_ms: row.get::<_, i64>(5)?.max(0) as u64,
            file_size: row.get::<_, i64>(6)?.max(0) as u64,
            location: row.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Send one or more `.m4b` / `.m4a` / `.mp3` audiobook chapters to the device's Books app.
pub async fn add_audiobooks(
    provider: &dyn IdeviceProvider,
    files: &[&Path],
    album_override: Option<&str>,
    artist_override: Option<&str>,
    host_name: &str,
    trace_dir: &Path,
) -> Result<AudiobookSyncReport> {
    ensure!(!files.is_empty(), "no audiobook files provided");
    validate_host_name(host_name)?;

    let mut chapters = Vec::with_capacity(files.len());
    let mut chapter_map: HashMap<String, AudiobookChapter> = HashMap::new();
    for (idx, &path) in files.iter().enumerate() {
        let ch = load_audiobook_chapter(path, (idx + 1) as u32, album_override, artist_override)?;
        chapter_map.insert(ch.pid.to_string(), ch.clone());
        chapters.push(ch);
    }

    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC for audiobook sync")?;
    let deadline = Instant::now() + SESSION_TIMEOUT;
    let library_id = read_library_id_or_default(&mut afc).await;
    for dir in [
        "/Airlock",
        "/Airlock/Media",
        "/iTunes_Control",
        "/iTunes_Control/Sync",
        "/iTunes_Control/Sync/Media",
        "/iTunes_Control/Music",
    ] {
        ensure_dir(&mut afc, dir).await?;
    }

    let mut atc = timeout_at(deadline, Atc::connect(provider))
        .await
        .context("timed out connecting to com.apple.atc")?
        .context("connecting to com.apple.atc")?;
    let mut seq = 0usize;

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
                            Value::String("Media".into()),
                            Value::String("Keybag".into()),
                        ]),
                    ),
                    (
                        "DataclassAnchors",
                        dict([("Media", Value::String("0".into()))]),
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

    let (media_anchor, device_grappa) = loop {
        let msg = recv_atc_plist(&mut atc, deadline).await?;
        match command_name(&msg).as_deref() {
            Some("ReadyForSync") => {
                let anchor_str = msg
                    .as_dictionary()
                    .and_then(|d| d.get("Params"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("DataclassAnchors"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("Media"))
                    .and_then(|v| v.as_string())
                    .unwrap_or("0");
                let anchor = anchor_str.parse::<u32>().unwrap_or(0);
                let grappa = msg
                    .as_dictionary()
                    .and_then(|d| d.get("Params"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("DeviceInfo"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("Grappa"))
                    .and_then(|v| v.as_data())
                    .context("ReadyForSync missing DeviceInfo.Grappa")?
                    .to_vec();
                break (anchor, grappa);
            }
            Some("SyncFailed") => bail!("device rejected audiobook sync: {msg:?}"),
            Some("ConnectionInvalid") => bail!("device closed audiobook sync before ReadyForSync"),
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
    };

    // Build Sync_{anchor:08}.plist + .cig
    let sync_plist_bytes = encode_audiobook_sync_plist(media_anchor, &chapters)?;
    let grappa_session =
        signing::FixedHostSession::from_reply(&signing::HOST_REQUEST, &device_grappa)?;
    let cig_bytes = grappa_session.sign(&sync_plist_bytes)?;

    let plist_path = format!("/iTunes_Control/Sync/Media/Sync_{media_anchor:08}.plist");
    let cig_path = format!("{plist_path}.cig");
    remove_if_exists(&mut afc, &plist_path).await?;
    write_afc_file(&mut afc, &plist_path, &sync_plist_bytes).await?;
    remove_if_exists(&mut afc, &cig_path).await?;
    write_afc_file(&mut afc, &cig_path, &cig_bytes).await?;

    let next_anchor = media_anchor
        .checked_add(1)
        .context("Media anchor overflow")?;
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
                        dict([("Media", Value::String(next_anchor.to_string()))]),
                    ),
                    (
                        "SyncTypes",
                        dict([
                            ("Media", Value::String("1".into())),
                            ("Keybag", Value::String("1".into())),
                        ]),
                    ),
                ]),
            ),
        ]),
    )
    .await?;

    loop {
        let msg = recv_atc_plist(&mut atc, deadline).await?;
        match command_name(&msg).as_deref() {
            Some("SyncFinished") => break,
            Some("AssetManifest") => {
                let ids = extract_media_asset_ids(&msg);
                if !ids.is_empty() {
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
                for asset_id in ids {
                    let ch = chapter_map.remove(&asset_id).with_context(|| {
                        format!("device requested unexpected Media AssetID {asset_id}")
                    })?;
                    send_media_progress(&mut atc, &mut seq, trace_dir, deadline, &asset_id, 0.0)
                        .await?;
                    let stage_path = format!("/Airlock/Media/{asset_id}");
                    remove_if_exists(&mut afc, &stage_path).await?;
                    write_afc_file(&mut afc, &stage_path, &ch.bytes).await?;

                    let folder =
                        format!("/iTunes_Control/Music/F{:02}", (ch.pid.unsigned_abs() % 50));
                    ensure_dir(&mut afc, &folder).await?;
                    let dest_name = format!("{}.{}", random_four_letters()?, ch.ext);
                    let dest_path = format!("{folder}/{dest_name}");

                    send_media_progress(&mut atc, &mut seq, trace_dir, deadline, &asset_id, 1.0)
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
                                    ("AssetID", Value::String(asset_id)),
                                    ("AssetPath", Value::String(dest_path)),
                                    ("Dataclass", Value::String("Media".into())),
                                ]),
                            ),
                        ]),
                    )
                    .await?;
                }
            }
            Some("SyncFailed") => bail!("audiobook sync failed on device: {msg:?}"),
            Some("ConnectionInvalid") => bail!("device closed audiobook sync unexpectedly"),
            _ => {}
        }
    }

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

    Ok(AudiobookSyncReport { added: chapters })
}

/// Remove one or more audiobook chapters from the device by their `pid` (`Media` dataclass).
pub async fn remove_audiobooks(
    provider: &dyn IdeviceProvider,
    pids: &[i64],
    host_name: &str,
    trace_dir: &Path,
) -> Result<Vec<i64>> {
    ensure!(!pids.is_empty(), "no audiobook PIDs provided for removal");
    validate_host_name(host_name)?;

    let mut afc = afc_proto::connect_checked(provider)
        .await
        .context("connecting AFC for audiobook removal")?;
    let deadline = Instant::now() + SESSION_TIMEOUT;
    let library_id = read_library_id_or_default(&mut afc).await;
    for dir in [
        "/iTunes_Control",
        "/iTunes_Control/Sync",
        "/iTunes_Control/Sync/Media",
    ] {
        ensure_dir(&mut afc, dir).await?;
    }

    let mut atc = timeout_at(deadline, Atc::connect(provider))
        .await
        .context("timed out connecting to com.apple.atc")?
        .context("connecting to com.apple.atc")?;
    let mut seq = 0usize;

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
                            Value::String("Media".into()),
                            Value::String("Keybag".into()),
                        ]),
                    ),
                    (
                        "DataclassAnchors",
                        dict([("Media", Value::String("0".into()))]),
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

    let (media_anchor, device_grappa) = loop {
        let msg = recv_atc_plist(&mut atc, deadline).await?;
        match command_name(&msg).as_deref() {
            Some("ReadyForSync") => {
                let anchor_str = msg
                    .as_dictionary()
                    .and_then(|d| d.get("Params"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("DataclassAnchors"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("Media"))
                    .and_then(|v| v.as_string())
                    .unwrap_or("0");
                let anchor = anchor_str.parse::<u32>().unwrap_or(0);
                let grappa = msg
                    .as_dictionary()
                    .and_then(|d| d.get("Params"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("DeviceInfo"))
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("Grappa"))
                    .and_then(|v| v.as_data())
                    .context("ReadyForSync missing DeviceInfo.Grappa")?
                    .to_vec();
                break (anchor, grappa);
            }
            Some("SyncFailed") => bail!("device rejected audiobook removal: {msg:?}"),
            Some("ConnectionInvalid") => {
                bail!("device closed audiobook removal before ReadyForSync")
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
    };

    let sync_plist_bytes = encode_audiobook_delete_plist(media_anchor, pids)?;
    let grappa_session =
        signing::FixedHostSession::from_reply(&signing::HOST_REQUEST, &device_grappa)?;
    let cig_bytes = grappa_session.sign(&sync_plist_bytes)?;

    let plist_path = format!("/iTunes_Control/Sync/Media/Sync_{media_anchor:08}.plist");
    let cig_path = format!("{plist_path}.cig");
    remove_if_exists(&mut afc, &plist_path).await?;
    write_afc_file(&mut afc, &plist_path, &sync_plist_bytes).await?;
    remove_if_exists(&mut afc, &cig_path).await?;
    write_afc_file(&mut afc, &cig_path, &cig_bytes).await?;

    let next_anchor = media_anchor
        .checked_add(1)
        .context("Media anchor overflow")?;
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
                        dict([("Media", Value::String(next_anchor.to_string()))]),
                    ),
                    (
                        "SyncTypes",
                        dict([
                            ("Media", Value::String("1".into())),
                            ("Keybag", Value::String("1".into())),
                        ]),
                    ),
                ]),
            ),
        ]),
    )
    .await?;

    loop {
        let msg = recv_atc_plist(&mut atc, deadline).await?;
        match command_name(&msg).as_deref() {
            Some("SyncFinished") => break,
            Some("SyncFailed") => bail!("audiobook removal failed on device: {msg:?}"),
            Some("ConnectionInvalid") => bail!("device closed audiobook removal unexpectedly"),
            _ => {}
        }
    }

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

    Ok(pids.to_vec())
}

fn encode_audiobook_delete_plist(revision: u32, pids: &[i64]) -> Result<Vec<u8>> {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let now = Date::from(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
    let ops: Vec<Value> = pids
        .iter()
        .map(|&pid| {
            dict([
                ("operation", Value::String("delete_track".into())),
                ("pid", Value::Integer(pid.into())),
            ])
        })
        .collect();
    let mut root = Dictionary::new();
    root.insert("revision".into(), Value::Integer((revision as i64).into()));
    root.insert("timestamp".into(), Value::Date(now));
    root.insert("operations".into(), Value::Array(ops));

    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(root))
        .context("encoding audiobook delete plist")?;
    Ok(out)
}

fn load_audiobook_chapter(
    path: &Path,
    default_track: u32,
    album_override: Option<&str>,
    artist_override: Option<&str>,
) -> Result<AudiobookChapter> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Audiobook");
    let orig_tagged = lofty::probe::Probe::open(path)
        .with_context(|| format!("probing {}", path.display()))?
        .read()
        .with_context(|| format!("reading tags/audio info from {}", path.display()))?;
    let orig_tag = orig_tagged
        .primary_tag()
        .or_else(|| orig_tagged.first_tag());

    let title = orig_tag
        .and_then(|t| t.title().map(|s| s.into_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| stem.to_string());
    let artist = artist_override
        .map(ToString::to_string)
        .or_else(|| orig_tag.and_then(|t| t.artist().map(|s| s.into_owned())))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown Author".to_string());
    let album = album_override
        .map(ToString::to_string)
        .or_else(|| orig_tag.and_then(|t| t.album().map(|s| s.into_owned())))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| title.clone());
    let genre = orig_tag
        .and_then(|t| t.genre().map(|s| s.into_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Audiobook".to_string());
    let track_number = orig_tag.and_then(|t| t.track()).unwrap_or(default_track);

    let (bytes, props_source) = match ext.as_str() {
        "m4b" | "m4a" => {
            let bytes = std::fs::read(path)
                .with_context(|| format!("reading audiobook {}", path.display()))?;
            ensure!(
                !bytes.is_empty(),
                "audiobook file {} is empty",
                path.display()
            );
            (bytes, orig_tagged)
        }
        "mp3" => {
            let tmp_m4b = std::env::temp_dir().join(format!(
                "rustunes-mp3-to-m4b-{}-{}.m4b",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let status = std::process::Command::new("ffmpeg")
                .args(["-y", "-v", "error", "-i"])
                .arg(path)
                .args(["-vn", "-c:a", "aac", "-b:a", "128k", "-f", "ipod"])
                .arg(&tmp_m4b)
                .status()
                .context("running ffmpeg to convert MP3 audiobook to M4B")?;
            if !status.success() {
                let _ = std::fs::remove_file(&tmp_m4b);
                bail!(
                    "ffmpeg failed converting {} to .m4b (exit {status})",
                    path.display()
                );
            }
            let bytes = std::fs::read(&tmp_m4b)
                .with_context(|| format!("reading converted M4B {}", tmp_m4b.display()));
            let probed = lofty::probe::Probe::open(&tmp_m4b)
                .and_then(|p| p.read())
                .with_context(|| format!("probing converted M4B {}", tmp_m4b.display()));
            let _ = std::fs::remove_file(&tmp_m4b);
            let bytes = bytes?;
            ensure!(
                !bytes.is_empty(),
                "converted M4B for {} is empty",
                path.display()
            );
            (bytes, probed?)
        }
        _ => bail!(
            "unsupported audiobook format '{}' (expected .m4b, .m4a, or .mp3)",
            path.display()
        ),
    };

    let props = props_source.properties();
    let total_time_ms = (props.duration().as_millis() as u64).max(1000);
    let sample_rate = props.sample_rate().unwrap_or(44_100) as f64;
    let bit_rate = props.audio_bitrate().unwrap_or(65);

    Ok(AudiobookChapter {
        pid: random_nonzero_i64()?,
        title,
        artist,
        album,
        genre,
        track_number,
        total_time_ms,
        sample_rate,
        bit_rate,
        audio_format: 502,
        ext: "m4b".to_string(),
        bytes,
    })
}

fn encode_audiobook_sync_plist(revision: u32, chapters: &[AudiobookChapter]) -> Result<Vec<u8>> {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let now = Date::from(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));

    let mut ops = Vec::with_capacity(chapters.len());
    for ch in chapters {
        let item = dict([
            ("is_audio_book", Value::Boolean(true)),
            ("title", Value::String(ch.title.clone())),
            ("artist", Value::String(ch.artist.clone())),
            ("album", Value::String(ch.album.clone())),
            ("genre", Value::String(ch.genre.clone())),
            (
                "track_number",
                Value::Integer((ch.track_number as i64).into()),
            ),
            (
                "total_time_ms",
                Value::Integer((ch.total_time_ms as i64).into()),
            ),
            ("sort_name", Value::String(ch.title.clone())),
            ("sort_artist", Value::String(ch.artist.clone())),
            ("sort_album", Value::String(ch.album.clone())),
            ("album_artist", Value::String(String::new())),
            ("composer", Value::String(String::new())),
            ("comment", Value::String(String::new())),
            ("date_created", Value::Date(now)),
        ]);
        let stats = dict([
            ("user_rating", Value::Integer(0.into())),
            ("has_been_played", Value::Boolean(false)),
            ("play_count_recent", Value::Integer(0.into())),
            ("play_count_user", Value::Integer(0.into())),
            ("skip_count_user", Value::Integer(0.into())),
            ("skip_count_recent", Value::Integer(0.into())),
        ]);
        let avformat = dict([
            (
                "audio_format",
                Value::Integer((ch.audio_format as i64).into()),
            ),
            ("bit_rate", Value::Integer((ch.bit_rate as i64).into())),
            ("sample_rate", Value::Real(ch.sample_rate)),
        ]);
        let op = dict([
            ("operation", Value::String("insert_track".into())),
            ("pid", Value::Integer(ch.pid.into())),
            (
                "location",
                dict([("kind", Value::String("MPEG audio file".into()))]),
            ),
            ("avformat_info", avformat),
            ("item", item),
            ("item_stats", stats),
        ]);
        ops.push(op);
    }

    let mut root = Dictionary::new();
    root.insert("revision".into(), Value::Integer((revision as i64).into()));
    root.insert("timestamp".into(), Value::Date(now));
    root.insert("operations".into(), Value::Array(ops));

    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(root))
        .context("encoding audiobook sync plist")?;
    Ok(out)
}

async fn send_media_progress(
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
                    ("Dataclass", Value::String("Media".into())),
                ]),
            ),
        ]),
    )
    .await
}

fn extract_media_asset_ids(value: &Value) -> Vec<String> {
    let Some(arr) = value
        .as_dictionary()
        .and_then(|d| d.get("Params"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("AssetManifest"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("Media"))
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

fn random_nonzero_i64() -> Result<i64> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    let mut buf = [0u8; 8];
    loop {
        f.read_exact(&mut buf)?;
        let val = i64::from_le_bytes(buf);
        if val != 0 {
            return Ok(val);
        }
    }
}

fn random_four_letters() -> Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    let mut buf = [0u8; 4];
    f.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| (b'A' + (b % 26)) as char).collect())
}
