//! The phone's screen scale over an offline, read-only AFC connection: the
//! listing that finds it, covers read at the scale it finds, and a kept proof
//! reused at the sizes of its own scale only.
use super::tests::{TestTrace, control, encoded_jpeg, encoded_jpeg_sized};
use super::*;
use crate::engine::state::audio_index::cache::{
    self, CoverProof, Mode, PhoneStat, cover_verified, select_for_tests,
};
use music_protocol::protocol::trace::OutputAllowance;
use music_protocol::protocol::transfer::{CaptureControl, EvidenceMode};
use music_protocol::test_support::afc::FakePhone;

const SUFFIX: &str = "a0/6716a80c98398cc0cb0a245f8e347fc804a84f";

fn capture() -> CaptureControl {
    CaptureControl {
        deadline: Instant::now() + Duration::from_secs(30),
        cancelled: Arc::new(AtomicBool::new(false)),
    }
}

/// A read-only summary connection to `phone`, the kind cover checks open, with
/// the phone serving it until the connection is dropped.
fn connect(
    phone: FakePhone,
    trace: &Path,
    operations: usize,
) -> (Transfer, tokio::task::JoinHandle<FakePhone>) {
    let (endpoint, peer) = tokio::io::duplex(64 * 1024);
    let afc = Transfer::from_test_duplex_with_output(
        endpoint,
        trace,
        &capture(),
        operations,
        EvidenceMode::ReadonlySummary,
        OutputAllowance::new(1 << 20, 64),
    )
    .unwrap();
    let peer = idevice::Idevice::new(Box::new(peer), "offline-afc-peer");
    (afc, tokio::spawn(phone.serve(peer)))
}

/// A phone whose `Caches` holds these folders; `None` leaves `Caches` out.
fn phone(folders: Option<&[&str]>) -> FakePhone {
    let mut directories = vec![
        "iTunes_Control".to_owned(),
        "iTunes_Control/iTunes".to_owned(),
        ARTWORK_ROOT.to_owned(),
        format!("{ARTWORK_ROOT}/Originals"),
        format!("{ARTWORK_ROOT}/Originals/a0"),
    ];
    if let Some(folders) = folders {
        directories.push(renditions::CACHES.to_owned());
        for folder in folders {
            directories.push(format!("{}/{folder}", renditions::CACHES));
            directories.push(format!("{}/{folder}/a0", renditions::CACHES));
        }
    }
    let directories: Vec<&str> = directories.iter().map(String::as_str).collect();
    FakePhone::new(&directories)
}

/// The rendition probe receipts in `trace`, by name.
fn probes(trace: &Path) -> Vec<String> {
    let mut probes: Vec<String> = fs::read_dir(trace)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("derivative-probe-"))
                .collect()
        })
        .unwrap_or_default();
    probes.sort();
    probes
}

/// What `rendition_scale` finds on `phone`, its receipt, and the number of
/// requests it took.
async fn scale_of(phone: FakePhone) -> (Result<Option<Scale>>, serde_json::Value, usize) {
    let trace = TestTrace::new();
    let (mut afc, server) = connect(phone, &trace.0, 3);
    let scale = rendition_scale(&mut afc, &trace.0, &control()).await;
    drop(afc);
    let phone = server.await.unwrap();
    let receipt =
        serde_json::from_slice(&fs::read(trace.0.join("rendition-scale.json")).unwrap()).unwrap();
    (scale, receipt, phone.log.len())
}

#[tokio::test]
async fn the_phone_scale_comes_from_its_cover_size_folders() {
    // An artist picture's 150x150 says nothing about covers.
    let (scale, receipt, requests) = scale_of(phone(Some(&["150x150", "371x371", "96x96"]))).await;
    assert_eq!(scale.unwrap(), Some(Scale::X2));
    assert_eq!(receipt["scale"], "2x");
    assert_eq!(
        receipt["cover_size_folders"],
        serde_json::json!(["371x371", "96x96"])
    );
    assert_eq!(receipt["phone_writes"], 0);
    assert!(requests <= 3, "{requests} requests");

    let (scale, receipt, _) = scale_of(phone(Some(&["180x180", "556x556", "480x480"]))).await;
    assert_eq!(scale.unwrap(), Some(Scale::X3));
    assert_eq!(receipt["scale"], "3x");

    // No cover has a rendition yet: the scale is not known.
    for folders in [None, Some(&["150x150"][..])] {
        let (scale, receipt, _) = scale_of(phone(folders)).await;
        assert_eq!(scale.unwrap(), None);
        assert_eq!(receipt["scale"], "unknown");
    }

    let (scale, receipt, _) = scale_of(phone(Some(&["556x556", "371x371"]))).await;
    let error = scale.unwrap_err();
    assert!(is_mixed_scales(&error));
    let error = format!("{error:#}");
    assert!(error.contains("two kinds of screen"), "{error}");
    assert!(error.contains("please report this"), "{error}");
    assert_eq!(receipt["scale"], "both");
}

/// A phone whose `Caches` holds `folders`, with a `width` x `height` cover
/// original and, when `rendition` names its edge, a rendition of it there;
/// and what the cover check expects of that cover.
fn phone_with_cover(
    folders: Option<&[&str]>,
    (width, height): (u16, u16),
    rendition: Option<u16>,
) -> (FakePhone, TrackArtworkExpectation) {
    let mut phone = phone(folders);
    let original = encoded_jpeg_sized(width, height);
    phone.file(&format!("{ARTWORK_ROOT}/Originals/{SUFFIX}"), &original);
    if let Some(edge) = rendition {
        phone.file(
            &renditions::derivative_path(SUFFIX, edge).unwrap(),
            &encoded_jpeg(edge),
        );
    }
    let expected = TrackArtworkExpectation {
        cache_id: 677,
        bytes: original.len() as u64,
        sha256: Sha256::digest(&original).into(),
    };
    (phone, expected)
}

/// One cover checked as `verify_track_group` checks each of its group: the
/// listing first, then the cover's original and rendition read at the scale
/// it found, and the rendition decoded. The decoded size (None for a cover
/// without a rendition) and the probes recorded.
async fn read_cover(
    phone: FakePhone,
    expected: TrackArtworkExpectation,
) -> (Result<Option<(u16, u16)>>, Vec<String>) {
    let trace = TestTrace::new();
    let (mut afc, server) = connect(phone, &trace.0, 64);
    let selected = TrackReadbackPlan {
        relative_path: SUFFIX.into(),
        observed_album_cache_id: None,
    };
    let control = control();
    let read = async {
        let scale = rendition_scale(&mut afc, &trace.0, &control).await?;
        let read = start_track(&mut afc, &expected, &selected, scale, &trace.0, &control).await?;
        let Some(mut derivative) = read.derivative else {
            return Ok(None);
        };
        let decoded = decode(&mut derivative, &control).await?;
        let (_, width, height, _) = derivative.finish(decoded)?;
        Ok(Some((width, height)))
    }
    .await;
    drop(afc);
    server.await.unwrap();
    (read, probes(&trace.0))
}

#[tokio::test]
async fn covers_are_read_at_the_scale_one_listing_finds() {
    let probed = |edges: &[u16]| -> Vec<String> {
        let mut names: Vec<String> = edges
            .iter()
            .map(|edge| format!("derivative-probe-{edge}.json"))
            .collect();
        names.sort();
        names
    };
    // A 2x phone's cover is read at its largest 2x size, the only one probed.
    let (phone, expected) = phone_with_cover(Some(&["96x96", "371x371"]), (400, 400), Some(371));
    let (read, probes) = read_cover(phone, expected).await;
    assert_eq!(read.unwrap(), Some((371, 371)));
    assert_eq!(probes, probed(&[371]));

    // On a 2x phone a 120x100 cover must have a rendition at 96.
    let (phone, expected) = phone_with_cover(Some(&["96x96"]), (120, 100), None);
    let (read, probes) = read_cover(phone, expected).await;
    let error = format!("{:#}", read.unwrap_err());
    assert!(
        error.contains("no qualified permanent artwork rendition"),
        "{error}"
    );
    assert_eq!(probes, probed(&Scale::X2.edges()));

    // On a 3x phone it has none, and its original is the whole proof.
    let (phone, expected) = phone_with_cover(Some(&["556x556"]), (120, 100), None);
    let (read, probes) = read_cover(phone, expected).await;
    assert_eq!(read.unwrap(), None);
    assert_eq!(probes, probed(&Scale::X3.edges()));

    // While no cover has a rendition, the scale is not known: both sets are
    // probed, and a cover under 144 px passes as on a 3x phone.
    let both: Vec<u16> = Scale::ALL.into_iter().flat_map(Scale::edges).collect();
    for folders in [None, Some(&["150x150"][..])] {
        let (phone, expected) = phone_with_cover(folders, (120, 100), None);
        let (read, probes) = read_cover(phone, expected).await;
        assert_eq!(read.unwrap(), None);
        assert_eq!(probes, probed(&both));
    }
    let (phone, expected) = phone_with_cover(None, (150, 150), None);
    let (read, _) = read_cover(phone, expected).await;
    assert!(read.is_err());

    // Folders of both scales refuse before any cover is probed.
    let (phone, expected) = phone_with_cover(Some(&["556x556", "371x371"]), (400, 400), Some(371));
    let (read, probes) = read_cover(phone, expected).await;
    assert!(is_mixed_scales(&read.unwrap_err()));
    assert!(probes.is_empty());
}

/// A kept proof of a cover, a phone holding that cover, and the check that
/// reuses the proof.
struct Kept {
    proof: CoverProof,
    phone: FakePhone,
    check: TrackCheck,
    plan: TrackReadbackPlan,
    /// Where the check's traces go, removed when the test ends.
    traces: TestTrace,
}

/// A kept proof of a cover whose rendition is at `edge`, and a phone holding
/// that cover's original and rendition at the proof's stats.
fn kept(edge: u16) -> Kept {
    let cover = b"synthetic cover original".to_vec();
    let rendition = b"synthetic rendition".to_vec();
    let original_path = format!("{ARTWORK_ROOT}/Originals/{SUFFIX}");
    let derivative_path = renditions::derivative_path(SUFFIX, edge).unwrap();
    let folder = format!("{edge}x{edge}");
    let mut phone = phone(Some(&[folder.as_str()]));
    phone.file(&original_path, &cover);
    phone.file(&derivative_path, &rendition);
    for (path, birthtime, mtime) in [(&original_path, "10", "20"), (&derivative_path, "11", "21")] {
        phone.set_attribute(path, "st_birthtime", Some(birthtime));
        phone.set_attribute(path, "st_mtime", Some(mtime));
    }
    let stat = |bytes: &[u8], birthtime, mtime| PhoneStat {
        file_bytes: bytes.len() as u64,
        birthtime,
        mtime,
    };
    let proof = CoverProof {
        original_path,
        original: stat(&cover, 10, 20),
        original_sha256: Sha256::digest(&cover).into(),
        derivative_path,
        derivative: stat(&rendition, 11, 21),
        derivative_sha256: [2; 32],
        width: edge,
        height: edge,
        rgb24: Some((u64::from(edge).pow(2) * 3, [3; 32])),
    };
    let traces = TestTrace::new();
    let check = TrackCheck {
        target: 1,
        expected: TrackArtworkExpectation {
            cache_id: 677,
            bytes: cover.len() as u64,
            sha256: Sha256::digest(&cover).into(),
        },
        trace: traces.0.join("cover"),
    };
    let plan = TrackReadbackPlan {
        relative_path: SUFFIX.into(),
        observed_album_cache_id: None,
    };
    Kept {
        proof,
        phone,
        check,
        plan,
        traces,
    }
}

/// `reuse_tracks` on the phone for the one cover `kept` holds a proof of: the
/// rendition edge it reuses, if any, and the probes it recorded.
async fn reuse(kept: Kept) -> (Option<u16>, Vec<String>) {
    let Kept {
        proof,
        phone,
        check,
        plan,
        traces: _traces,
    } = kept;
    let device = [7; 32];
    let proofs = TestTrace::new();
    let config = cache::Config::new(proofs.0.clone(), Mode::Reuse);
    select_for_tests(&config, &device);
    let trace = TestTrace::new();
    let checks = [check];
    let reads = cache::scope(Some(config), async {
        cover_verified(&device, &proof);
        let (mut afc, server) = connect(phone, &trace.0, REUSE_OPS.try_into().unwrap());
        let reads = reuse_tracks(&mut afc, &device, &checks, &[plan], &[true], &control())
            .await
            .map_err(|(_, error)| error)
            .unwrap();
        drop(afc);
        let phone = server.await.unwrap();
        assert!(phone.log.len() as u64 <= REUSE_OPS);
        reads
    })
    .await;
    let edge = reads
        .into_iter()
        .next()
        .flatten()
        .and_then(|read| read.derivative)
        .map(|derivative| derivative.edge);
    (edge, probes(&checks[0].trace))
}

#[tokio::test]
async fn a_kept_2x_proof_is_reused_at_2x_sizes_only() {
    let (edge, probes) = reuse(kept(354)).await;
    assert_eq!(edge, Some(354));
    assert_eq!(
        probes,
        ["derivative-probe-354.json", "derivative-probe-371.json"]
    );

    // A larger 2x rendition that appeared since is read in full instead.
    let mut larger = kept(354);
    larger.phone.tree.insert(
        format!("{}/371x371", renditions::CACHES),
        music_protocol::test_support::afc::Node::Directory,
    );
    larger
        .phone
        .file(&renditions::derivative_path(SUFFIX, 371).unwrap(), b"newer");
    let (edge, _) = reuse(larger).await;
    assert_eq!(edge, None);
}

#[tokio::test]
async fn a_kept_3x_proof_is_reused_as_before() {
    let (edge, probes) = reuse(kept(556)).await;
    assert_eq!(edge, Some(556));
    assert_eq!(probes, ["derivative-probe-556.json"]);
}
