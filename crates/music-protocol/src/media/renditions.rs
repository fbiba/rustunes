//! Observed, fully decoded artwork renditions. Pure path/geometry rules;
//! these helpers grant no read, mutation, absence, or completion authority.
use anyhow::{Context, Result, ensure};

pub const ARTWORK_ROOT: &str = "iTunes_Control/iTunes/Artwork";
/// The folder that holds one subfolder per rendition size, `<edge>x<edge>`.
pub const CACHES: &str = "iTunes_Control/iTunes/Artwork/Caches";

/// The screen scale that sets a phone's rendition sizes: the phone renders
/// each song cover size MusicLibrary's `com.apple.Music.artworkConfig` lists
/// in points (185.5, 177, 160, 130 and 48) at it, rounded down (185.5 x 3 =
/// 556.5 gives 556). Observed directory names alone do not qualify a raster
/// size; they only tell which of these known sets a phone uses. Which phones
/// have which scale comes from Apple's published screen specifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    /// The 2x screens among the phones that run iOS 26 or later: iPhone 11
    /// and iPhone SE (2nd and 3rd generation).
    X2,
    /// Every other iPhone that runs iOS 26 or later.
    X3,
}

impl Scale {
    pub const ALL: [Scale; 2] = [Scale::X3, Scale::X2];

    /// How many rendition sizes each scale has.
    pub const EDGES: usize = 5;

    /// The rendition edges in the order they are read: the largest first, the
    /// one most square covers get, then the other entropy-qualified sizes.
    pub const fn edges(self) -> [u16; Self::EDGES] {
        match self {
            Scale::X3 => [556, 531, 480, 390, 144],
            Scale::X2 => [371, 354, 320, 260, 96],
        }
    }

    /// The smallest rendition edge: a cover whose longer side is under it
    /// gets no rendition, since the phone never enlarges.
    pub const fn smallest(self) -> u16 {
        let edges = self.edges();
        edges[edges.len() - 1]
    }

    pub const fn name(self) -> &'static str {
        match self {
            Scale::X2 => "2x",
            Scale::X3 => "3x",
        }
    }

    /// The scale whose sizes include `edge`; the two sets share none.
    pub fn of_edge(edge: u16) -> Option<Scale> {
        Scale::ALL
            .into_iter()
            .find(|scale| scale.edges().contains(&edge))
    }

    /// The scale of a folder in `CACHES` named after one of its cover sizes
    /// (`556x556`), or None for any other name: the phone keeps folders for
    /// other images there too (an artist picture's `150x150`).
    pub fn of_folder(name: &str) -> Option<Scale> {
        parse_geometry(name).and_then(Scale::of_edge)
    }
}

/// What the folders of cover sizes in `CACHES` show of a phone's scale. The
/// phone makes a size's folder only once some cover has a rendition of that
/// size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheScale {
    /// No folder of a cover size exists yet.
    Unknown,
    Known(Scale),
    /// Folders of both scales' cover sizes exist.
    Both,
}

impl CacheScale {
    /// From the scales of the folders `Scale::of_folder` recognised.
    pub fn of_folders(scales: impl IntoIterator<Item = Scale>) -> CacheScale {
        scales
            .into_iter()
            .fold(CacheScale::Unknown, |seen, scale| match seen {
                CacheScale::Unknown => CacheScale::Known(scale),
                CacheScale::Known(known) if known == scale => seen,
                _ => CacheScale::Both,
            })
    }

    pub const fn name(self) -> &'static str {
        match self {
            CacheScale::Unknown => "unknown",
            CacheScale::Known(scale) => scale.name(),
            CacheScale::Both => "both",
        }
    }
}

/// The edges to probe for one cover, in order: the phone's, or both sets when
/// its scale is not known yet.
pub fn probe_edges(scale: Option<Scale>) -> Vec<u16> {
    match scale {
        Some(scale) => scale.edges().to_vec(),
        None => Scale::ALL.into_iter().flat_map(Scale::edges).collect(),
    }
}

/// The longer side under which a cover gets no rendition: the phone's
/// smallest edge, or a 3x phone's while the scale is not known. Then no cover
/// on the phone has a rendition of any cover size, and a 2x phone is expected
/// to make one for every cover of 96 px or more, as a 3x phone did for every
/// cover of 144 px or more. So a cover of 96 to 143 px without one is taken
/// to be on a 3x phone, which makes it none.
pub fn without_rendition_below(scale: Option<Scale>) -> u16 {
    match scale {
        Some(scale) => scale.smallest(),
        None => Scale::X3.smallest(),
    }
}

/// Whether `edge` is a rendition size of either scale. Geometry checks use
/// this: the edge itself comes from a path probed with the phone's sizes.
pub fn is_qualified_edge(edge: u16) -> bool {
    Scale::of_edge(edge).is_some()
}

/// `NxN` with a canonical decimal edge, or None.
fn parse_geometry(name: &str) -> Option<u16> {
    let (width, height) = name.split_once('x')?;
    let edge: u16 = width.parse().ok()?;
    (width == height && edge.to_string() == width).then_some(edge)
}

pub fn validate_relative_path(relative: &str) -> Result<()> {
    ensure!(
        relative.len() == 41
            && relative.as_bytes()[2] == b'/'
            && relative
                .bytes()
                .enumerate()
                .all(|(i, b)| i == 2 || b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "artwork suffix must be canonical 2hex/38hex"
    );
    Ok(())
}

pub fn derivative_path(relative: &str, edge: u16) -> Result<String> {
    ensure!(
        is_qualified_edge(edge),
        "unqualified artwork rendition edge"
    );
    validate_relative_path(relative)?;
    Ok(format!("{CACHES}/{edge}x{edge}/{relative}"))
}

pub fn parse_cache_path(path: &str) -> Result<(u16, &str)> {
    let tail = path
        .strip_prefix(CACHES)
        .and_then(|tail| tail.strip_prefix('/'))
        .context("unsupported artwork cache root")?;
    let (geometry, relative) = tail
        .split_once('/')
        .context("artwork cache geometry absent")?;
    validate_relative_path(relative)?;
    let edge = parse_geometry(geometry)
        .filter(|&edge| is_qualified_edge(edge))
        .context("unqualified artwork cache geometry")?;
    Ok((edge, relative))
}

/// A rendition's longer side is its cache path's edge; a cover that is not
/// square keeps its aspect (720x719 gives 556x555).
pub fn rgb24_bytes(width: u16, height: u16) -> Result<u64> {
    ensure!(
        is_qualified_edge(width.max(height)) && width.min(height) > 0,
        "unqualified artwork raster geometry"
    );
    Ok(u64::from(width) * u64::from(height) * 3)
}

#[cfg(test)]
mod tests {
    use super::*;
    const SUFFIX: &str = "a0/6716a80c98398cc0cb0a245f8e347fc804a84f";

    #[test]
    fn edges_are_the_point_sizes_at_each_scale_rounded_down() {
        // The song cover sizes of `com.apple.Music.artworkConfig`, in points.
        const POINT_SIZES: [f64; 5] = [185.5, 177.0, 160.0, 130.0, 48.0];
        for (scale, factor) in [(Scale::X2, 2.0), (Scale::X3, 3.0)] {
            let derived = POINT_SIZES.map(|points: f64| (points * factor).floor() as u16);
            assert_eq!(scale.edges(), derived, "{}", scale.name());
        }
        assert_eq!(Scale::X3.smallest(), 144);
        assert_eq!(Scale::X2.smallest(), 96);
        for edge in Scale::X3.edges() {
            assert!(!Scale::X2.edges().contains(&edge));
        }
    }

    #[test]
    fn exact_qualified_geometry_and_canonical_paths_only() {
        for scale in Scale::ALL {
            for edge in scale.edges() {
                assert_eq!(Scale::of_edge(edge), Some(scale));
                let path = derivative_path(SUFFIX, edge).unwrap();
                assert_eq!(parse_cache_path(&path).unwrap(), (edge, SUFFIX));
                assert_eq!(rgb24_bytes(edge, edge).unwrap(), u64::from(edge).pow(2) * 3);
                assert_eq!(
                    rgb24_bytes(edge, edge - 1).unwrap(),
                    u64::from(edge) * u64::from(edge - 1) * 3
                );
                assert!(rgb24_bytes(edge + 1, edge).is_err());
                assert!(rgb24_bytes(edge, 0).is_err());
            }
        }
        // 150 and 180 are an artist picture's sizes, not a cover's.
        for edge in [0, 150, 180, 370, 555, u16::MAX] {
            assert_eq!(Scale::of_edge(edge), None);
            assert!(derivative_path(SUFFIX, edge).is_err());
            assert!(rgb24_bytes(edge, edge).is_err());
        }
        for bad in [
            "../6716a80c98398cc0cb0a245f8e347fc804a84f",
            "A0/6716a80c98398cc0cb0a245f8e347fc804a84f",
            "a0/short",
        ] {
            assert!(derivative_path(bad, 531).is_err());
        }
        for geometry in ["0531x0531", "531x480", "354x200", "150x150", "+96x+96"] {
            assert!(
                parse_cache_path(&format!("{ARTWORK_ROOT}/Caches/{geometry}/{SUFFIX}")).is_err()
            );
        }
    }

    #[test]
    fn scale_from_cache_folder_names() {
        use CacheScale::{Both, Known, Unknown};
        let scale = |names: &[&str]| {
            CacheScale::of_folders(names.iter().filter_map(|name| Scale::of_folder(name)))
        };
        assert_eq!(scale(&[]), Unknown);
        assert_eq!(scale(&["150x150", "180x180", "306x306"]), Unknown);
        assert_eq!(scale(&["556x556", "480x480"]), Known(Scale::X3));
        assert_eq!(scale(&["150x150", "144x144"]), Known(Scale::X3));
        assert_eq!(
            scale(&["96x96", "260x260", "320x320", "354x354", "371x371"]),
            Known(Scale::X2)
        );
        // A music video's 354x200 is not a 2x cover size.
        assert_eq!(scale(&["354x200", "556x556"]), Known(Scale::X3));
        assert_eq!(scale(&["0556x0556", "371x371"]), Known(Scale::X2));
        assert_eq!(scale(&["556x556", "371x371"]), Both);
        assert_eq!(scale(&["371x371", "556x556", "354x354"]), Both);
        assert_eq!(
            [Unknown, Known(Scale::X2), Known(Scale::X3), Both].map(CacheScale::name),
            ["unknown", "2x", "3x", "both"]
        );
    }

    #[test]
    fn probes_and_bound_for_known_and_unknown_scales() {
        assert_eq!(probe_edges(Some(Scale::X3)), [556, 531, 480, 390, 144]);
        assert_eq!(probe_edges(Some(Scale::X2)), [371, 354, 320, 260, 96]);
        assert_eq!(
            probe_edges(None),
            [556, 531, 480, 390, 144, 371, 354, 320, 260, 96]
        );
        assert_eq!(without_rendition_below(Some(Scale::X3)), 144);
        assert_eq!(without_rendition_below(Some(Scale::X2)), 96);
        assert_eq!(without_rendition_below(None), 144);
    }
}
