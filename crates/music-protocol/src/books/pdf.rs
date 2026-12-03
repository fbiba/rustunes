//! Bounded PDF reader and lightweight `/Info` metadata extractor.

use anyhow::{Context, Result, ensure};
use std::path::Path;

const MAX_PDF_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ParsedPdf {
    pub title: String,
    pub author: String,
    pub bytes: Vec<u8>,
}

/// Read a `.pdf` file, verify its `%PDF-` header, and extract `/Title` and `/Author`
/// if present in an uncompressed `/Info` dictionary.
pub fn read_pdf(path: &Path) -> Result<ParsedPdf> {
    let meta = std::fs::metadata(path).with_context(|| format!("stat PDF {}", path.display()))?;
    ensure!(
        meta.len() > 0 && meta.len() <= MAX_PDF_BYTES as u64,
        "PDF size {} is out of bounds (1..={MAX_PDF_BYTES})",
        meta.len()
    );
    let bytes = std::fs::read(path).with_context(|| format!("reading PDF {}", path.display()))?;
    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled");
    parse_pdf_bytes(bytes, fallback_title)
}

pub fn parse_pdf_bytes(bytes: Vec<u8>, fallback_title: &str) -> Result<ParsedPdf> {
    ensure!(
        bytes.starts_with(b"%PDF-"),
        "file does not start with %PDF- signature"
    );
    let title = extract_pdf_info_string(&bytes, b"/Title")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.to_string());
    let author = extract_pdf_info_string(&bytes, b"/Author").unwrap_or_default();
    Ok(ParsedPdf {
        title,
        author,
        bytes,
    })
}

fn extract_pdf_info_string(data: &[u8], key: &[u8]) -> Option<String> {
    let pos = data.windows(key.len()).position(|w| w == key)?;
    let mut i = pos + key.len();
    while i < data.len() && data[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= data.len() || data[i] != b'(' {
        return None;
    }
    i += 1;
    let mut raw = Vec::new();
    let mut depth = 1usize;
    let mut escaped = false;
    while i < data.len() && raw.len() < 1024 {
        let b = data[i];
        i += 1;
        if escaped {
            raw.push(match b {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                other => other,
            });
            escaped = false;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'(' => {
                depth += 1;
                raw.push(b);
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                raw.push(b);
            }
            other => raw.push(other),
        }
    }
    if raw.starts_with(&[0xFE, 0xFF]) && raw.len() >= 2 && raw.len() % 2 == 0 {
        let utf16: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&utf16)
            .ok()
            .map(|s| s.trim().to_string())
    } else {
        String::from_utf8(raw).ok().map(|s| s.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_pdf_title_and_author_or_falls_back() {
        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Title (My Book) /Author (Jane Doe) >>\nendobj\n";
        let parsed = parse_pdf_bytes(pdf.to_vec(), "fallback").unwrap();
        assert_eq!(parsed.title, "My Book");
        assert_eq!(parsed.author, "Jane Doe");

        let bare = b"%PDF-1.7\n%%EOF\n";
        let parsed2 = parse_pdf_bytes(bare.to_vec(), "test_book_pdf").unwrap();
        assert_eq!(parsed2.title, "test_book_pdf");
        assert_eq!(parsed2.author, "");
    }

    #[test]
    fn rejects_non_pdf() {
        assert!(parse_pdf_bytes(b"NOT A PDF".to_vec(), "x").is_err());
    }
}
