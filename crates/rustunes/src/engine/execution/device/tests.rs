use super::*;
fn row(id: &str, handle: u32, connection_type: Connection) -> UsbmuxdDevice {
    UsbmuxdDevice {
        udid: id.into(),
        device_id: handle,
        connection_type,
    }
}
#[test]
fn exact_usb_selection_preserves_default_ambiguity_refusal() {
    let rows = usb_only(vec![
        row("BBBB", 2, Connection::Usb),
        row("AAAA", 1, Connection::Usb),
        row("WIFI", 3, Connection::Network("127.0.0.1".parse().unwrap())),
    ])
    .unwrap();
    assert_eq!(
        rows.iter().map(|d| d.udid.as_str()).collect::<Vec<_>>(),
        vec!["AAAA", "BBBB"]
    );
    assert!(select_device(rows.clone(), None).is_err());
    assert_eq!(
        select_device(rows.clone(), Some("BBBB")).unwrap().device_id,
        2
    );
    assert!(select_device(rows.clone(), Some("bbbb")).is_err());
    assert!(select_device(rows, Some("WIFI")).is_err());
    assert!(
        select_device(Vec::new(), None)
            .unwrap_err()
            .to_string()
            .contains("no iPhone")
    );
    assert_eq!(
        select_device(vec![row("ONLY", 1, Connection::Usb)], None)
            .unwrap()
            .udid,
        "ONLY"
    );
}
#[test]
fn invalid_device_identifiers_are_refused() {
    for s in ["", " space", "slash/value", "a\0b", "α"] {
        assert!(valid_identifier(s).is_err());
    }
    assert!(valid_identifier(&"A".repeat(129)).is_err());
}
#[test]
fn ambiguous_rows_and_untrusted_socket_values_fail_locally() {
    assert!(
        usb_only(vec![
            row("SAME", 1, Connection::Usb),
            row("SAME", 2, Connection::Usb)
        ])
        .is_err()
    );
    assert!(
        usb_only(vec![
            row("AAAA", 1, Connection::Usb),
            row("BBBB", 1, Connection::Usb)
        ])
        .is_err()
    );
    assert!(usb_only(vec![row("BAD\u{1b}", 1, Connection::Usb)]).is_err());
    assert!(usb_only(vec![row("A", 1, Connection::Usb); 257]).is_err());
    assert!(
        matches!(socket_address(Some("/tmp/private.sock".into())).unwrap(),UsbmuxdAddr::UnixSocket(p) if p=="/tmp/private.sock")
    );
    for s in ["relative.sock", "127.0.0.1:27015", "/tmp/a\0b"] {
        assert!(socket_address(Some(s.into())).is_err());
    }
}

#[tokio::test]
async fn explicit_task_scopes_isolate_selection_and_refuse_unconfigured_discovery() {
    assert!(selection().is_err());
    assert!(address().is_err());
    let left = scope(
        Config::new(Some("LEFT".into()), Some("/tmp/left.sock".into())).unwrap(),
        async {
            tokio::task::yield_now().await;
            assert_eq!(selection().unwrap().as_deref(), Some("LEFT"));
            assert!(
                matches!(address().unwrap(), UsbmuxdAddr::UnixSocket(path) if path == "/tmp/left.sock")
            );
        },
    );
    let right = scope(Config::new(Some("RIGHT".into()), None).unwrap(), async {
        tokio::task::yield_now().await;
        assert_eq!(selection().unwrap().as_deref(), Some("RIGHT"));
    });
    tokio::join!(left, right);
    assert!(selection().is_err());
}

#[tokio::test]
async fn offline_configuration_keeps_socket_validation_at_discovery_boundary() {
    let config = Config::new(None, Some("relative.sock".into())).unwrap();
    scope(config, async {
        assert!(
            address()
                .unwrap_err()
                .to_string()
                .contains("absolute local Unix socket")
        );
    })
    .await;
}

#[tokio::test]
async fn wifi_is_chosen_only_by_explicit_configuration() {
    scope(Config::default(), async {
        assert!(wifi_config().unwrap().is_none());
    })
    .await;
    let address: IpAddr = "192.0.2.16".parse().unwrap();
    let config = Config::new(Some("PHONE".into()), None)
        .unwrap()
        .over_wifi(Some(address), Some("/tmp/remembered".into()));
    scope(config, async move {
        let wifi = wifi_config().unwrap().unwrap();
        assert_eq!(wifi.address, Some(address));
        assert_eq!(wifi.pairing_records, Path::new("/var/lib/lockdown"));
        assert_eq!(
            wifi.remembered.as_deref(),
            Some(Path::new("/tmp/remembered"))
        );
        assert_eq!(selection().unwrap().as_deref(), Some("PHONE"));
        assert!(found().unwrap().is_none());
    })
    .await;
}

#[test]
fn usb_provider_keeps_its_identifier_and_transport() {
    let provider = DeviceProvider::usb(UsbmuxdProvider {
        addr: UsbmuxdAddr::UnixSocket("/tmp/never-opened.sock".into()),
        tag: 0,
        udid: "00008140-AAAA".into(),
        device_id: 7,
        label: "other".into(),
    });
    assert_eq!(provider.udid, "00008140-AAAA");
    assert_eq!(provider.transport(), Transport::Usb);
    assert_eq!(provider.label(), LABEL);
}

fn found_slot() -> *const Mutex<Option<wifi::Found>> {
    CURRENT.try_with(|scope| Arc::as_ptr(&scope.found)).unwrap()
}

#[tokio::test]
async fn nested_scopes_of_one_wifi_configuration_share_the_found_phone() {
    let address: IpAddr = "192.0.2.16".parse().unwrap();
    let wifi = || Config::default().over_wifi(Some(address), None);
    scope(wifi(), async {
        let outer = found_slot();
        // The engine's own nested scope reuses the phone the CLI found first.
        scope(wifi(), async { assert_eq!(found_slot(), outer) }).await;
        // Another transport, address or explicit device discovers on its own.
        scope(Config::default(), async { assert_ne!(found_slot(), outer) }).await;
        let elsewhere = Config::default().over_wifi(Some("192.0.2.17".parse().unwrap()), None);
        scope(elsewhere, async { assert_ne!(found_slot(), outer) }).await;
        let explicit = Config::new(Some("PHONE".into()), None)
            .unwrap()
            .over_wifi(Some(address), None);
        scope(explicit, async { assert_ne!(found_slot(), outer) }).await;
    })
    .await;
    let pinned = || {
        Config::new(Some("PHONE".into()), None)
            .unwrap()
            .over_wifi(Some(address), None)
    };
    scope(pinned(), async {
        let outer = found_slot();
        scope(pinned(), async {
            assert_eq!(found_slot(), outer);
            assert_eq!(selection().unwrap().as_deref(), Some("PHONE"));
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn the_latest_snapshot_is_shared_with_nested_scopes_of_one_configuration() {
    assert!(remembered_snapshot().is_none());
    scope(Config::default(), async {
        assert!(remembered_snapshot().is_none());
        scope(Config::default(), async {
            remember_snapshot(Path::new("/runs/a/snapshot"));
        })
        .await;
        assert_eq!(
            remembered_snapshot().as_deref(),
            Some(Path::new("/runs/a/snapshot"))
        );
        let other = Config::new(None, Some("/tmp/other.sock".into())).unwrap();
        scope(other, async { assert!(remembered_snapshot().is_none()) }).await;
    })
    .await;
    scope(Config::default(), async {
        assert!(remembered_snapshot().is_none())
    })
    .await;
}

/// A socket file nothing serves, as a stopped daemon leaves one. It is bound
/// but never listens, so a connection is refused for certain: a listener that
/// was dropped stays open in a child another test is spawning until that child
/// execs, and accepts connections meanwhile.
fn leave_socket_file(path: &Path) {
    use std::os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    };
    let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(socket >= 0, "{}", std::io::Error::last_os_error());
    // Closes the descriptor when dropped; the socket file stays.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let name = path.as_os_str().as_bytes();
    assert!(name.len() < address.sun_path.len());
    for (to, from) in address.sun_path.iter_mut().zip(name) {
        *to = *from as libc::c_char;
    }
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
}

#[tokio::test]
async fn a_usbmuxd_socket_nothing_serves_says_how_to_start_it() {
    let directory = scratch("usbmuxd-stopped");
    // No socket file, and one that a stopped daemon left behind.
    let missing = directory.join("missing");
    let stale = directory.join("stale");
    leave_socket_file(&stale);
    for path in [missing, stale] {
        let address = UsbmuxdAddr::UnixSocket(path.to_str().unwrap().to_owned());
        let error = format!("{:#}", enumerate(&address).await.unwrap_err());
        assert!(
            error.starts_with("connecting to usbmuxd, which is not running; plug the iPhone in"),
            "{error}"
        );
    }
}

/// A scratch directory of this test's own, removed when it is dropped. A
/// socket path holds at most 107 bytes, so a long temporary directory gives
/// way to /tmp.
struct Scratch(PathBuf);
impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scratch(name: &str) -> Scratch {
    let base = Some(std::env::temp_dir())
        .filter(|base| base.as_os_str().len() <= 64)
        .unwrap_or_else(|| "/tmp".into());
    let directory = base.join(format!("rustunes-or-wifi-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    Scratch(directory)
}

/// A stand-in usbmuxd in `directory` that answers each ListDevices with
/// `usb` (phones over USB) and one phone over the network; with `None` it
/// closes every connection unanswered.
fn usbmuxd(directory: &Path, usb: Option<&[&str]>) -> OsString {
    use std::io::{Read, Write};
    let socket = directory.join("usbmuxd");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let usb: Option<Vec<String>> = usb.map(|ids| ids.iter().map(|&id| id.to_owned()).collect());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some(usb) = &usb else { continue };
            let mut header = [0; 16];
            if stream.read_exact(&mut header).is_err() {
                continue;
            }
            let length = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize - 16;
            let mut body = vec![0; length];
            if stream.read_exact(&mut body).is_err() {
                continue;
            }
            let device = |handle: usize, udid: &str, connection: &str| {
                let mut properties = plist::Dictionary::new();
                properties.insert("ConnectionType".into(), connection.into());
                properties.insert("SerialNumber".into(), udid.into());
                if connection == "Network" {
                    // A sockaddr_in for 192.0.2.9, as usbmuxd sends it.
                    let mut address = vec![0x10, 0x02, 0, 0, 192, 0, 2, 9];
                    address.resize(16, 0);
                    properties.insert("NetworkAddress".into(), plist::Value::Data(address));
                }
                let mut device = plist::Dictionary::new();
                device.insert("DeviceID".into(), (handle as u64).into());
                device.insert("Properties".into(), properties.into());
                plist::Value::from(device)
            };
            let mut list: Vec<_> = usb
                .iter()
                .enumerate()
                .map(|(index, udid)| device(index + 1, udid, "USB"))
                .collect();
            list.push(device(100, "ON-WIFI", "Network"));
            let mut reply = plist::Dictionary::new();
            reply.insert("DeviceList".into(), list.into());
            let mut body = Vec::new();
            plist::to_writer_xml(&mut body, &reply).unwrap();
            let mut packet = (body.len() as u32 + 16).to_le_bytes().to_vec();
            packet.extend_from_slice(&header[4..]);
            packet.extend(body);
            let _ = stream.write_all(&packet);
        }
    });
    socket.into_os_string()
}

async fn resolved(selected: Option<&str>, socket: OsString) -> Result<Config> {
    Config::new(selected.map(str::to_owned), Some(socket))
        .unwrap()
        .or_wifi(Some("/tmp/remembered".into()))
        .await
}

#[tokio::test]
async fn a_phone_on_usb_keeps_usb() {
    let directory = scratch("on-usb");
    let config = resolved(None, usbmuxd(&directory, Some(&["PHONE"])))
        .await
        .unwrap();
    assert!(!config.is_wifi());
    assert_eq!(config.wifi_fallback(), None);
    // Several phones on USB keep USB too, which then asks for --device.
    let directory = scratch("several-on-usb");
    let config = resolved(None, usbmuxd(&directory, Some(&["AAAA", "BBBB"])))
        .await
        .unwrap();
    assert!(!config.is_wifi());
    let directory = scratch("selected-on-usb");
    let config = resolved(Some("BBBB"), usbmuxd(&directory, Some(&["AAAA", "BBBB"])))
        .await
        .unwrap();
    assert!(!config.is_wifi());
    assert_eq!(config.selected_device(), Some("BBBB"));
}

#[tokio::test]
async fn no_phone_on_usb_looks_over_wifi_as_wifi_does() {
    let directory = scratch("none-on-usb");
    // The phone usbmuxd lists over the network is not on USB.
    let config = resolved(None, usbmuxd(&directory, Some(&[])))
        .await
        .unwrap();
    assert_eq!(config.wifi_fallback(), Some(NoUsbPhone::NotListed));
    assert!(config.is_wifi());
    // A command printed for later looks on USB again, then over Wi-Fi.
    assert_eq!(config.command_options(), "");
    scope(config, async {
        let wifi = wifi_config().unwrap().unwrap();
        assert_eq!(wifi.address, None);
        assert_eq!(wifi.pairing_records, Path::new("/var/lib/lockdown"));
        assert_eq!(
            wifi.remembered.as_deref(),
            Some(Path::new("/tmp/remembered"))
        );
    })
    .await;
    // The selected phone missing from USB is looked for over Wi-Fi, even
    // with another one plugged in.
    let directory = scratch("other-on-usb");
    let config = resolved(Some("BBBB"), usbmuxd(&directory, Some(&["AAAA"])))
        .await
        .unwrap();
    assert_eq!(config.wifi_fallback(), Some(NoUsbPhone::NotListed));
    assert_eq!(config.selected_device(), Some("BBBB"));
}

#[tokio::test]
async fn a_stopped_usbmuxd_looks_over_wifi_and_a_failing_one_is_an_error() {
    let directory = scratch("stopped");
    let config = resolved(None, directory.join("no-usbmuxd").into_os_string())
        .await
        .unwrap();
    assert_eq!(config.wifi_fallback(), Some(NoUsbPhone::NoUsbmuxd));
    // A usbmuxd that is there but does not answer is not taken for no phone.
    let directory = scratch("failing");
    assert!(resolved(None, usbmuxd(&directory, None)).await.is_err());
    // A socket address that is not one is refused, as on USB.
    assert!(resolved(None, "relative.sock".into()).await.is_err());
}

#[tokio::test]
async fn chosen_wifi_is_kept_as_chosen() {
    let address: IpAddr = "192.0.2.16".parse().unwrap();
    let chosen = Config::new(None, Some("relative.sock".into()))
        .unwrap()
        .over_wifi(Some(address), None);
    // No usbmuxd is asked, so the socket address is not even checked.
    let config = chosen
        .or_wifi(Some("/tmp/remembered".into()))
        .await
        .unwrap();
    assert!(config.is_wifi());
    assert_eq!(config.wifi_fallback(), None);
    assert_eq!(config.command_options(), " --wifi-address 192.0.2.16");
    let bonjour = Config::default().over_wifi(None, None);
    assert_eq!(bonjour.command_options(), " --wifi");
}
