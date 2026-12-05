//! Bounded EPUB (ZIP) extraction and OPF metadata reader.
//!
//! Uses `flate2` (already in the workspace) so no extra ZIP crate is needed.

use anyhow::{Context, Result, bail, ensure};
use flate2::read::DeflateDecoder;
use std::io::Read;
use std::path::Path;

const MAX_ENTRIES: usize = 10_000;
const MAX_TOTAL_UNCOMPRESSED: u64 = 512 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// Extracted EPUB file entry with a validated relative forward-slash path.
#[derive(Clone, Debug)]
pub struct EpubFileEntry {
    pub rel_path: String,
    pub data: Vec<u8>,
}

/// Parsed EPUB metadata and unpacked entries.
#[derive(Clone, Debug)]
pub struct ParsedEpub {
    pub title: String,
    pub author: String,
    pub entries: Vec<EpubFileEntry>,
}

/// Read an `.epub` file from disk, unpack its ZIP entries in memory (bounded),
/// and extract `<dc:title>` and `<dc:creator>` from the OPF package document.
pub fn read_epub(path: &Path) -> Result<ParsedEpub> {
    let zip_bytes =
        std::fs::read(path).with_context(|| format!("reading EPUB {}", path.display()))?;
    parse_epub_bytes(
        &zip_bytes,
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Untitled"),
    )
}

pub fn parse_epub_bytes(zip_bytes: &[u8], fallback_title: &str) -> Result<ParsedEpub> {
    let entries = unpack_zip_entries(zip_bytes)?;
    let (title, author) = extract_opf_metadata(&entries, fallback_title);
    Ok(ParsedEpub {
        title,
        author,
        entries,
    })
}

fn unpack_zip_entries(data: &[u8]) -> Result<Vec<EpubFileEntry>> {
    let eocd_pos = find_eocd(data)?;
    let total_entries = u16::from_le_bytes(data[eocd_pos + 10..eocd_pos + 12].try_into()?) as usize;
    let cd_offset = u32::from_le_bytes(data[eocd_pos + 16..eocd_pos + 20].try_into()?) as usize;
    ensure!(
        total_entries <= MAX_ENTRIES,
        "EPUB has too many ZIP entries ({total_entries})"
    );
    ensure!(
        cd_offset <= eocd_pos,
        "invalid ZIP central directory offset"
    );

    let mut pos = cd_offset;
    let mut total_uncompressed: u64 = 0;
    let mut out = Vec::with_capacity(total_entries);

    for _ in 0..total_entries {
        ensure!(
            pos + 46 <= data.len() && &data[pos..pos + 4] == b"PK\x01\x02",
            "corrupt ZIP central directory header"
        );
        let method = u16::from_le_bytes(data[pos + 10..pos + 12].try_into()?);
        let comp_size = u32::from_le_bytes(data[pos + 20..pos + 24].try_into()?) as u64;
        let uncomp_size = u32::from_le_bytes(data[pos + 24..pos + 28].try_into()?) as u64;
        let name_len = u16::from_le_bytes(data[pos + 28..pos + 30].try_into()?) as usize;
        let extra_len = u16::from_le_bytes(data[pos + 30..pos + 32].try_into()?) as usize;
        let comment_len = u16::from_le_bytes(data[pos + 32..pos + 34].try_into()?) as usize;
        let local_offset = u32::from_le_bytes(data[pos + 42..pos + 46].try_into()?) as usize;

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        ensure!(name_end <= data.len(), "truncated ZIP filename");
        let raw_name = std::str::from_utf8(&data[name_start..name_end])
            .context("non-UTF-8 entry name in EPUB")?;
        pos = name_end + extra_len + comment_len;

        // Skip directory entries; directories are created implicitly when uploading.
        if raw_name.ends_with('/') {
            continue;
        }
        let rel_path = sanitize_zip_rel_path(raw_name)?;

        ensure!(
            uncomp_size <= MAX_ENTRY_BYTES,
            "EPUB entry {rel_path} exceeds size limit"
        );
        total_uncompressed = total_uncompressed
            .checked_add(uncomp_size)
            .context("EPUB total size overflow")?;
        ensure!(
            total_uncompressed <= MAX_TOTAL_UNCOMPRESSED,
            "EPUB total uncompressed size exceeds limit"
        );

        ensure!(
            local_offset + 30 <= data.len()
                && &data[local_offset..local_offset + 4] == b"PK\x03\x04",
            "corrupt ZIP local file header for {rel_path}"
        );
        let l_name_len =
            u16::from_le_bytes(data[local_offset + 26..local_offset + 28].try_into()?) as usize;
        let l_extra_len =
            u16::from_le_bytes(data[local_offset + 28..local_offset + 30].try_into()?) as usize;
        let payload_start = local_offset + 30 + l_name_len + l_extra_len;
        let payload_end = payload_start + comp_size as usize;
        ensure!(
            payload_end <= data.len(),
            "truncated ZIP payload for {rel_path}"
        );
        let compressed = &data[payload_start..payload_end];

        let decompressed = match method {
            0 => {
                ensure!(
                    comp_size == uncomp_size,
                    "stored ZIP entry size mismatch for {rel_path}"
                );
                compressed.to_vec()
            }
            8 => {
                let decoder = DeflateDecoder::new(compressed);
                let mut buf = Vec::with_capacity(uncomp_size as usize);
                decoder
                    .take(MAX_ENTRY_BYTES + 1)
                    .read_to_end(&mut buf)
                    .with_context(|| format!("deflating EPUB entry {rel_path}"))?;
                ensure!(
                    buf.len() as u64 == uncomp_size,
                    "deflated size mismatch for {rel_path}"
                );
                buf
            }
            other => bail!("unsupported ZIP compression method {other} for {rel_path}"),
        };

        out.push(EpubFileEntry {
            rel_path,
            data: decompressed,
        });
    }

    Ok(out)
}

fn find_eocd(data: &[u8]) -> Result<usize> {
    if data.len() < 22 {
        bail!("file is too small to be a valid EPUB/ZIP archive");
    }
    let min_pos = data.len().saturating_sub(22 + 65_535);
    for pos in (min_pos..=data.len() - 22).rev() {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes(data[pos + 20..pos + 22].try_into()?) as usize;
            if pos + 22 + comment_len == data.len() {
                return Ok(pos);
            }
        }
    }
    bail!("EPUB is missing ZIP end-of-central-directory record")
}

fn sanitize_zip_rel_path(raw: &str) -> Result<String> {
    ensure!(
        !raw.is_empty() && !raw.starts_with('/') && !raw.contains('\\') && !raw.contains('\0'),
        "unsafe path in EPUB: {raw}"
    );
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "unsafe path segment in EPUB: {raw}"
        );
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn extract_opf_metadata(entries: &[EpubFileEntry], fallback_title: &str) -> (String, String) {
    let find_entry = |target: &str| -> Option<&[u8]> {
        entries
            .iter()
            .find(|e| e.rel_path.eq_ignore_ascii_case(target))
            .map(|e| e.data.as_slice())
    };

    let opf_path = find_entry("META-INF/container.xml")
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(extract_rootfile_path);

    let opf_xml = opf_path
        .as_deref()
        .and_then(find_entry)
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.rel_path.to_ascii_lowercase().ends_with(".opf"))
                .map(|e| e.data.as_slice())
        })
        .and_then(|bytes| std::str::from_utf8(bytes).ok());

    let Some(xml) = opf_xml else {
        return (fallback_title.to_string(), String::new());
    };

    let title = extract_xml_tag_text(xml, "dc:title")
        .or_else(|| extract_xml_tag_text(xml, "title"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.to_string());
    let author = extract_xml_tag_text(xml, "dc:creator")
        .or_else(|| extract_xml_tag_text(xml, "creator"))
        .unwrap_or_default();
    (title, author)
}

fn extract_rootfile_path(container_xml: &str) -> Option<String> {
    let idx = container_xml.find("full-path=")?;
    let rest = &container_xml[idx + "full-path=".len()..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

fn extract_xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let start_idx = xml.find(&open_prefix)?;
    let after_prefix = &xml[start_idx + open_prefix.len()..];
    // Ensure tag boundary (space, `>`, or `/`)
    let next_ch = after_prefix.chars().next()?;
    if !next_ch.is_whitespace() && next_ch != '>' {
        return None;
    }
    let gt_idx = after_prefix.find('>')?;
    let content_start = &after_prefix[gt_idx + 1..];
    let close_tag = format!("</{tag}>");
    let end_idx = content_start.find(&close_tag)?;
    let raw = content_start[..end_idx].trim();
    Some(unescape_xml(raw))
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_test_epub_if_present_or_synthetic_zip() {
        // Minimal valid stored ZIP with container.xml and content.opf
        let container = br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = br#"<?xml version="1.0"?><package><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Test &amp; Book</dc:title><dc:creator>Ada Lovelace</dc:creator></metadata></package>"#;

        let zip = build_stored_zip(&[
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
        ]);
        let parsed = parse_epub_bytes(&zip, "fallback").unwrap();
        assert_eq!(parsed.title, "Test & Book");
        assert_eq!(parsed.author, "Ada Lovelace");
        assert_eq!(parsed.entries.len(), 3);
    }

    #[test]
    fn rejects_path_traversal_and_handles_deflate() {
        use flate2::{Compression, write::DeflateEncoder};
        use std::io::Write;

        assert!(sanitize_zip_rel_path("../secret").is_err());
        assert!(sanitize_zip_rel_path("/abs/path").is_err());
        assert!(sanitize_zip_rel_path("a\\b").is_err());

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        let plain = b"hello epub deflate";
        enc.write_all(plain).unwrap();
        let deflated = enc.finish().unwrap();

        let mut out = Vec::new();
        let mut cd = Vec::new();
        let name = b"OEBPS/ch1.xhtml";
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes()); // deflate
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(deflated.len() as u32).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&deflated);

        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&8u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(deflated.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(name);

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());

        let parsed = parse_epub_bytes(&out, "fallback").unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].data, plain);
    }

    fn build_stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method=0 (stored)
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}
