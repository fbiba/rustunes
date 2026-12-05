//! Parsing and serialization of `/Books/Books.plist` and `/Books/Sync/Books.plist`.

use anyhow::{Context, Result, bail};
use plist::{Date, Dictionary, Value};
use std::time::SystemTime;

/// Supported book formats for the `Book` ATC dataclass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookFormat {
    Epub,
    Pdf,
}

impl BookFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Epub => "epub",
            Self::Pdf => "pdf",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Epub => "application/epub",
            Self::Pdf => "application/pdf",
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "epub" => Some(Self::Epub),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }
}

/// A single `<dict>` entry inside `Books.plist -> Books`.
#[derive(Clone, Debug)]
pub struct BookEntry {
    pub persistent_id: String,
    pub name: String,
    pub artist: String,
    pub sort_name: String,
    pub extension: String,
    pub mime_type: String,
    pub path: String,
    raw: Dictionary,
}

impl BookEntry {
    /// Construct a new entry ready to be added to `/Books/Sync/Books.plist`.
    pub fn new(
        persistent_id: String,
        format: BookFormat,
        name: String,
        artist: String,
        sort_name: String,
    ) -> Self {
        let mut raw = Dictionary::new();
        raw.insert("Apple ID".into(), Value::String(String::new()));
        raw.insert("Artist".into(), Value::String(artist.clone()));
        raw.insert("DSID".into(), Value::String(String::new()));
        raw.insert(
            "Extension".into(),
            Value::String(format.extension().to_string()),
        );
        raw.insert("Flavor".into(), Value::String(String::new()));
        raw.insert("Genre".into(), Value::String(String::new()));
        raw.insert("Has Artwork".into(), Value::Boolean(false));
        raw.insert("Is Protected".into(), Value::Boolean(false));
        raw.insert("Item ID".into(), Value::String(String::new()));
        raw.insert("Kind".into(), Value::String("unknown".to_string()));
        raw.insert(
            "MIME Type".into(),
            Value::String(format.mime_type().to_string()),
        );
        raw.insert("Name".into(), Value::String(name.clone()));
        raw.insert("Package Hash".into(), Value::String(String::new()));
        raw.insert(
            "Page Progression Direction".into(),
            Value::String("default".to_string()),
        );
        raw.insert("Path".into(), Value::String(String::new()));
        raw.insert("Persistent ID".into(), Value::String(persistent_id.clone()));
        raw.insert("Publication Version".into(), Value::Integer(0.into()));
        raw.insert("Publisher Unique ID".into(), Value::String(String::new()));
        let secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let release_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        raw.insert("Release Date".into(), Value::Date(Date::from(release_time)));
        raw.insert("Sort Name".into(), Value::String(sort_name.clone()));
        raw.insert("Storefront ID".into(), Value::String(String::new()));

        Self {
            persistent_id,
            name,
            artist,
            sort_name,
            extension: format.extension().to_string(),
            mime_type: format.mime_type().to_string(),
            path: String::new(),
            raw,
        }
    }

    /// Parse from an existing plist dictionary, preserving any extra keys.
    pub fn from_dict(dict: Dictionary) -> Result<Self> {
        let get_str = |k: &str| -> String {
            dict.get(k)
                .and_then(|v| v.as_string())
                .unwrap_or_default()
                .to_string()
        };
        let persistent_id = get_str("Persistent ID");
        if persistent_id.is_empty() {
            bail!("book entry in Books.plist is missing Persistent ID");
        }
        Ok(Self {
            name: get_str("Name"),
            artist: get_str("Artist"),
            sort_name: get_str("Sort Name"),
            extension: get_str("Extension"),
            mime_type: get_str("MIME Type"),
            path: get_str("Path"),
            persistent_id,
            raw: dict,
        })
    }

    pub fn to_value(&self) -> Value {
        Value::Dictionary(self.raw.clone())
    }
}

/// Parse `/Books/Books.plist` (XML or binary plist) into a list of `BookEntry`.
pub fn parse_books_plist(bytes: &[u8]) -> Result<Vec<BookEntry>> {
    let value = plist::from_bytes::<Value>(bytes).context("parsing Books.plist")?;
    let root = value
        .as_dictionary()
        .context("Books.plist root must be a dictionary")?;
    let Some(books_val) = root.get("Books") else {
        return Ok(Vec::new());
    };
    let arr = books_val
        .as_array()
        .context("Books.plist 'Books' field must be an array")?;
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let dict = item
            .as_dictionary()
            .cloned()
            .context("each item in Books.plist 'Books' must be a dictionary")?;
        entries.push(BookEntry::from_dict(dict)?);
    }
    Ok(entries)
}

/// Serialize a list of `BookEntry` as UTF-8 XML plist for `/Books/Sync/Books.plist`.
pub fn encode_books_plist_xml(entries: &[BookEntry]) -> Result<Vec<u8>> {
    let mut root = Dictionary::new();
    let arr: Vec<Value> = entries.iter().map(BookEntry::to_value).collect();
    root.insert("Books".into(), Value::Array(arr));
    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, &Value::Dictionary(root))
        .context("encoding Books.plist as XML")?;
    Ok(out)
}

/// Generate a fresh uppercase UUID v4 string (`XXXXXXXX-XXXX-4XXX-YXXX-XXXXXXXXXXXX`).
pub fn new_uppercase_uuid_v4() -> Result<String> {
    let mut bytes = [0u8; 16];
    read_random_bytes(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

fn read_random_bytes(buf: &mut [u8]) -> Result<()> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom").context("opening /dev/urandom for UUID")?;
    f.read_exact(buf)
        .context("reading random bytes from /dev/urandom")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_xml_books_plist_preserves_entries_and_empty_list() {
        let empty = encode_books_plist_xml(&[]).unwrap();
        let parsed_empty = parse_books_plist(&empty).unwrap();
        assert!(parsed_empty.is_empty());

        let e1 = BookEntry::new(
            "4BE13442-5597-B549-8C3C-921A7B35A85A".into(),
            BookFormat::Epub,
            "Az aratás hajnala".into(),
            "Suzanne Collins".into(),
            "test_book_1".into(),
        );
        let e2 = BookEntry::new(
            "4F50A9EB-E6F3-8F4B-A472-93B8AB914A59".into(),
            BookFormat::Pdf,
            "test_book_pdf".into(),
            String::new(),
            "test_book_pdf".into(),
        );
        let xml = encode_books_plist_xml(&[e1, e2]).unwrap();
        let text = std::str::from_utf8(&xml).unwrap();
        assert!(text.contains("<string>application/epub</string>"));
        assert!(text.contains("<string>application/pdf</string>"));

        let parsed = parse_books_plist(&xml).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].persistent_id,
            "4BE13442-5597-B549-8C3C-921A7B35A85A"
        );
        assert_eq!(parsed[0].artist, "Suzanne Collins");
        assert_eq!(parsed[1].extension, "pdf");
        assert_eq!(parsed[1].mime_type, "application/pdf");
    }

    #[test]
    fn uuid_v4_format_is_uppercase_and_valid() {
        let u = new_uppercase_uuid_v4().unwrap();
        assert_eq!(u.len(), 36);
        assert_eq!(u.as_bytes()[8], b'-');
        assert_eq!(u.as_bytes()[13], b'-');
        assert_eq!(u.as_bytes()[14], b'4');
        assert_eq!(u.as_bytes()[18], b'-');
        assert_eq!(u.as_bytes()[23], b'-');
        assert!(
            u.chars()
                .all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
        );
    }
}
