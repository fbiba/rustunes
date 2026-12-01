# Transport: reaching the iPhone over USB and Wi-Fi

This chapter describes how a host reaches the stock iPhone Music sync services and how it moves bytes to them. Over USB the host talks to the phone through usbmuxd and lockdown. Over Wi-Fi the same lockdown, ATC, AFC, heartbeat and syslog services are reached by plain TCP with TLS, using only the pairing record created over USB. The chapter covers discovery (Bonjour and the authTag), the way a locked phone sleeps within seconds and how a host keeps it awake, the bulk I/O design of Apple's own Windows host (request sizes, connections, pipelining, readback), measured transfer speeds, and a phone-side resource leak in `afcd` that makes hashing on the phone unusable at scale. Message semantics of ATC belong to chapter 02.

## Contents

1. Scope and provenance
2. Evidence labels and conventions
3. Services and how they are started
4. USB transport on Linux
5. Wi-Fi transport
6. Keeping a Wi-Fi phone awake
7. How Apple's host moves files (AFC)
8. Does Apple read back or hash files?
9. The afcd GetFileHash leak
10. Measured transfer behaviour
11. Notes for implementers
12. Open questions
13. Evidence

## 1. Scope and provenance

Phone: iPhone17,2, iOS 27.0.1, build 24A446; the multicast wake trials of section 5.4 ran on iOS 27.2.1. Sections 3.2 and 5.8, and the paragraphs of sections 5.1 to 5.4 and 6.2 marked as static readings of `lockdownd`, describe the phone's own code. They come from a static reading of the firmware of iOS 27.2 (24B119) for the same model (chapter 09, section 13.1). Addresses there are those of `lockdownd` (`0x1000...`) and of the AirTrafficDevice framework in the dyld shared cache (`0x22b7...`). Where a binary's behaviour needed Apple's own source to interpret, the open-source mDNSResponder and XNU were read (section 13.4).

Host binaries analysed (Windows "Apple Devices" app, static analysis with objdump, strings and a small PE parser; nothing was executed for the static findings):

| Short name | Binary | Version | Image base |
| --- | --- | --- | --- |
| MD | MobileDevice.dll | 1827.100.17.2 (built 2026-02-19), from Apple Devices 1.1540.23042.0 | `0x180000000` |
| AMP | AMPDevicesAgent.exe | 1.6.4.90, Apple Devices 1.1540.23042.0 | `0x140000000` |
| AT | AirTrafficHost.dll | 4025.400.1.5, Apple Devices 1.1540.23042.0 | `0x180000000` |
| AMP2 | AMPDevicesAgent.exe | 1.6.4.94, Apple Devices 1.1540.24088.0 | `0x140000000` |
| AT2 | AirTrafficHost.dll | 4026.110.1.6, Apple Devices 1.1540.24088.0 | `0x180000000` |
| MD2 | MobileDevice.dll | 1860.2.5.1, Apple Devices 1.1540.24088.0 | `0x180000000` |
| MDNS | mDNSResponderDLL.dll | 3.1.0.2 (mDNSResponder-2096), Apple Devices 1.1540.24088.0 | `0x180000000` |
| MUX2 | AppleMobileDeviceProcess_main.dll | mux source tree 571.0.0.0.1, Apple Devices 1.1540.24088.0 | `0x180000000` |
| IMUX | AppleMobileDeviceService_main.dll | mux source tree 571.0.0.0.1, Apple Mobile Device Support 1860.49.2.1 (iTunes 12.13 for Windows) | `0x180000000` |
| MD64 | MobileDevice64.dll | 1860.49.2.1, Apple Mobile Device Support 1860.49.2.1 (iTunes 12.13 for Windows) | `0x180000000` |

The newer package (1.1540.24088.0) ships its own MobileDevice.dll (x64 at the package root, x86 under `AMDS32/`); an earlier version of this chapter said it shipped none. Its Wi-Fi connect and wake code (sections 5.1 and 5.4) and the Wi-Fi sync switch of section 5.8 were read in it; the rest of its transport code was not re-read. The package also carries its own Bonjour daemon (MDNS), which sends the wake of section 5.4. Its AMP contains the same key strings as AMP and the same hash call-site structure (section 8), but its copy and connection code was not re-read. Findings about AMP below refer to 1.6.4.90 unless stated. The binaries are not redistributed; this chapter gives only addresses and findings. A `VA` is the objdump address; `RVA` is the VA minus the image base. Function names are the DLL export where one exists, otherwise `sub_<RVA>` (labels chosen by the analyst).

MUX2, from the same package, is Apple's Windows counterpart of usbmuxd: it finds Wi-Fi phones by Bonjour and runs their heartbeat (sections 5.2 and 5.9). IMUX and MD64 are the mux and the device library of the support package that iTunes 12.13 for Windows installs. They were read only to compare iTunes' Wi-Fi discovery and wake with those of Apple Devices (sections 5.4 and 5.9). Addresses in MDNS, MUX2, IMUX and MD64 are RVAs.

Live observations come from a Linux host (Fedora, usbmuxd running) and the phone, over USB and over Wi-Fi. Section 13 lists the evidence by kind.

## 2. Evidence labels and conventions

| Label | Meaning |
| --- | --- |
| CONFIRMED | Seen on the wire, on the phone, or in disassembled or decompiled code or data flow. |
| INFERRED | Follows from confirmed facts or from names and analogy, but was not shown directly. |
| NOT FOUND | Searched for statically and absent. This is weaker than proof of absence, because indirect calls cannot be excluded. |
| OPEN | Not answered by the available evidence. |

Where a later measurement corrects an earlier statement, the later one is used and the correction is noted.

## 3. Services and how they are started

All sync work uses services started through lockdown. The services seen:

| Service | Purpose |
| --- | --- |
| `com.apple.atc` | AirTrafficHost Control: the sync message channel (chapter 02). Frames are a 4-byte little-endian length followed by a binary plist. |
| `com.apple.afc` | Apple File Conduit: file access to the media partition (`iTunes_Control/...`, `Airlock/...`). |
| `com.apple.mobile.heartbeat` | Keeps a host registered with the phone's power management; sends `SleepyTime` before sleep. |
| `com.apple.mobile.assertion_agent` | Creates power assertions on the phone. |
| `com.apple.syslog_relay` | Streams the phone's syslog. |
| `com.apple.mobile.notification_proxy` | Posts and observes notifications. |

Startup sequence on both transports:

1. Reach lockdown (TCP 62078 on the phone; through usbmuxd over USB).
2. `QueryType`, `GetValue`.
3. `StartSession` with the pairing record's HostID. The session switches to TLS (not the legacy mode).
4. `StartService` for each wanted service. The reply names a TCP port on the phone and says whether the service uses TLS (`EnableServiceSSL`). Every service in the table above did so over Wi-Fi.
5. Connect to that port and start TLS with the pairing record's host certificate and key.

Facts about the passive ATC start (CONFIRMED over USB): a host that only starts `com.apple.atc` and sends nothing receives four messages, in this order: `Capabilities`, `InstalledAssets`, `AssetMetrics`, `SyncAllowed`. Each has Session 0. After the host sends one `Ping`, the phone answers with `Pong`, `Capabilities`, `InstalledAssets`, `AssetMetrics`, `SyncAllowed` and a second `AssetMetrics`, with a different session number from the passive start (CONFIRMED over USB; see chapter 02). Over Wi-Fi the same exchange works when a heartbeat connection is open (section 6.2).

### 3.1 ATC connections cannot be reused after an error

CONFIRMED (client behaviour). A length-prefixed stream loses its frame boundary if a read is cancelled or fails part-way: the bytes already consumed are gone and the next read starts inside a payload. A client therefore has to treat an ATC connection as unusable after any read error, write error or cancelled read or write, and open a new one. Recovery by "trying again on the same socket" is not possible. The same rule applies to a send whose preparation failed locally.

### 3.2 What lockdown checks before it starts `com.apple.atc`

CONFIRMED (static, `lockdownd` of iOS 27.2). The service table is an XML plist inside `lockdownd`. The entry for `com.apple.atc` holds a label, the user `mobile` and an XPC service name, and none of the optional restrictions (`AllowUnactivatedService`, `USBOnlyService`, `DeveloperModeRequired`, `InstanceLimit`). `com.apple.afc` has `AllowUnactivatedService`.

`StartService` checks, in this order:

| Check | Failure | Address |
| --- | --- | --- |
| The request names a service | "did not specify a service to launch" | `0x100020810` |
| The phone was unlocked once since it started | `PasswordProtected` ("Device not unlocked since boot.") | `0x10002083c` |
| The phone was unlocked within the last 24 hours (true at once while it is unlocked) | "Device not unlocked within required time." | `0x100020844` |
| The connection is inside a lockdown session | "The connection is not within a session. We cannot start services." | `0x100020ac8` |
| The pair record is valid | "Invalid pair record." | `0x100020af0` |
| The phone is activated, because the entry lacks `AllowUnactivatedService` | "currently prohibited from running (device is not activated)" | `0x10001ffbc` |

None of these refers to iTunes, to setup by a computer or to an earlier sync. The two unlock checks apply to every service. A phone that no computer has ever synced therefore starts `com.apple.atc` for a paired host like any other phone.

Two related facts from the same reading:

- **`iTunesSetupComplete` gates nothing.** Apple's host writes `com.apple.mobile.iTunes / iTunesSetupComplete = true` through lockdown (chapter 10, section 6.5). On the phone the name occurs once, in the table of `lockdownd` that makes the key readable by a host. No code on the phone reads its value. CONFIRMED (static, same build): when a host reads a key of `com.apple.mobile.iTunes`, the special-case lookup of `lockdownd` (`0x100021280`, called from the value reader at `0x10000e4cc`) returns what ManagedConfiguration answers (`MCCopyCheckpointValue`, tail call at `0x1000215f0`). Only when that gives nothing does the reader fall back to its own stored value.
- **Pair records do not survive Setup Assistant.** When a new boot session starts while the phone is still in Setup Assistant, `lockdownd` deletes every pair record (`0x10001267c`, "Device is in buddy upon new boot session, deleting all existing pair records."). It also removes them when a USB host disconnects during setup (`0x10001751c`). A host should pair after the owner has finished setting the phone up.

## 4. USB transport on Linux

### 4.1 usbmuxd and pairing

CONFIRMED. Over USB the host speaks to the system usbmuxd daemon on its Unix socket. usbmuxd lists devices with a `ConnectionType` of `USB` (and `Network` for Wi-Fi devices it knows). A pairing record, created when the phone was first trusted, lives in `/var/lib/lockdown/<UDID>.plist` on this host and is readable by users. It holds the HostID, the host and root certificates and keys, and `WiFiMACAddress`. With this record alone a client can start a lockdown session without any new pairing step. CONFIRMED (static): Apple's agent validates the pairing at attach and pairs an unpaired phone with `AMDevicePairWithOptions` and `{ExtendedPairingErrors: true}` (AMP 1.6.4.94 `0x1405b9440`-`0x1405b94eb`), and `AirTrafficHost.dll` validates it again before it starts `com.apple.atc` and otherwise gives up with "failed to validate pairing - refusing to connect" (4026.110.1.6, string `0x18003ad30`).

A Linux host that already had a record needed no new Trust prompt. The phone reported ProductType `iPhone17,2`, ProductVersion `27.0.1`, BuildVersion `24A446`.

### 4.2 Discovery problems seen on Linux

CONFIRMED (brief):

- After a USB device had been handed back from a virtual machine, the kernel and `lsusb` saw the phone (vendor:product `05ac:12a8`, both interfaces with no kernel driver) and usbmuxd was running, but usbmuxd did not publish the device. Its journal showed a `release_interface` failure (`errno=22`) at the moment of the handoff and no later add event.
- Accepting the Trust prompt on the phone did not change this.
- A physical cable reconnect with the phone unlocked made usbmuxd publish the device at once, and the existing pairing record worked. This was repeated after another handoff: the first attempt found no device, the attempt after a reconnect succeeded. No daemon restart was needed in either case.
- A restart of the system usbmuxd service needs elevated rights and was not used.

The underlying cause of the missed re-discovery was not diagnosed (OPEN). The practical rule is: if usbmuxd lists no device although the kernel does, replug the cable with the phone unlocked.

### 4.3 Windows host connection survival

CONFIRMED. A fresh, unmodified Windows Apple Devices host survived an ordinary phone connection for 120 s with no instrumentation and no manual sync. A run with a dynamic-instrumentation observer attached terminated the host about 0.8 s after the USB attach. The cause of that termination was not identified (OPEN).

### 4.4 AFC primitives that matter on any transport

CONFIRMED from reading an open-source AFC client (the Rust `idevice` crate, version 0.1.68):

- Writes are already chunked at 1 MiB and each reply status is checked.
- Open modes are read-only, read-write (creates) and write-only (creates and truncates). There is no exclusive-create mode, so "stat, then open for writing" is not atomic.
- A file handle is not closed on drop. A client must close explicitly, including after a failed read or write. A stream "flush" or "shutdown" on a handle sends nothing to the phone and proves neither close nor durability.
- A client that collapses every stat error into "missing" or ignores close errors cannot be used to prove that a transfer completed. AFC status 8 is `ObjectNotFound`. A client that proves absence needs that exact status, not any stat error. (The phone returned status 8 for the audio file of a deleted track, read some minutes after the deletion session; chapter 2, section 9.2.)
- A read that can serve as evidence for one file is: stat, open read-only, ordered reads of the exact size, explicit close with its status checked, then stat again. Require a regular file whose attributes are the same before and after.

### 4.5 Services needed before the host does anything else

CONFIRMED over Wi-Fi (not tested over USB): `com.apple.atc` and `com.apple.mobile.assertion_agent` close the connection on the first message unless the host also has a `com.apple.mobile.heartbeat` connection open. The phone's syslog shows `atc` registering with `heartbeatd` for each link (`Watching: ... [pid=53 (atc ...)]`, `ATLegacyMessageLink ... wifi=1`).

No other service has to come first. CONFIRMED (static, AirTrafficHost 4026.110.1.6 and AMP 1.6.4.94): `AirTrafficHost.dll` opens `com.apple.atc` after it validates the pairing and starts a lockdown session, with no `com.apple.mobilesync` step, and Apple's sync runs its backup and MobileSync stages only after it has sent `RequestingSync` (`0x140570291`, then `0x14057044e` and `0x1405704f0`; chapter 08, section 4). The Linux host opens no MobileSync service, and its sessions complete (CONFIRMED).

## 5. Wi-Fi transport

### 5.1 The protocol works unchanged over TCP

CONFIRMED (phone on the same network and not plugged in). With only the pairing record saved by usbmuxd, a direct TCP connection gives the same services as usbmuxd:

- Lockdown on TCP 62078: `QueryType`, `GetValue`, `StartSession` with the record (TLS), and `UniqueDeviceID` inside the session.
- `StartService` returns a port on the phone for `com.apple.afc`, `com.apple.atc`, `com.apple.mobile.heartbeat` and `com.apple.syslog_relay`, all with `EnableServiceSSL`. Connecting and starting TLS with the record works.
- AFC read `MediaLibrary.sqlitedb` (3,149,824 bytes) in 0.44 s, about 7 MB/s, over that first connection.

The lockdown domain `com.apple.mobile.wireless_lockdown` reads `SupportsWifi` and `SupportsWifiSyncing`, `EnableWifiDebugging` true, and a `BonjourFullServiceName`. No `EnableWifiConnections` key was needed. Setting `EnableWifiConnections` to true (what Finder's "Show this iPhone when on Wi-Fi" does) made no difference.

CONFIRMED (static, `lockdownd` of iOS 27.2). `lockdownd` serves a client on a wireless interface only while at least one of `EnableWifiConnections`, `EnableWifiDebugging` and `EnableWifiPairing` is true; otherwise it drops the connection at once ("Killing the WiFi connection immediately.", `socket_accept_callback` `0x100025270`, at `0x1000255e8`). It advertises the phone over Bonjour only while `EnableWifiDebugging` or `EnableWifiConnections` is true (section 5.3). A phone with `EnableWifiDebugging` true therefore needs no other key. A passcode change sets `EnableWifiDebugging` to false (`password_changed_callback`, `0x1000267c0`, at `0x1000268c8`). CONFIRMED (static, same build): a phone that had only that key then stops advertising and refuses Wi-Fi clients until a host sets one of the keys again. `lockdownd` registers a watch that ties a change of each of the two keys to the Darwin notification `com.apple.mobile.lockdown.BonjourServiceChanged` (`0x10000d8d4`, called from `0x100011240`; the posting inside the key store was not traced). The callback of that notification (`0x10002657c`, then `0x100026aac`) withdraws the Bonjour services (`0x100005964`), drops the wireless connections and registers again only if `EnableWifiDebugging` or `EnableWifiConnections` is still true. The passcode callback does more: when Setup Assistant has finished (`SetupDone` of `com.apple.purplebuddy`, `0x1000296b4`) and pair-record rolling is not switched off (feature flag `MobileLockdown/DisablePairingRecordSecurityRolling` and automation mode, `0x10000cd9c`), it walks its list of pair records, removes each file and also removes the remote-pairing records (`0x100014f24`, `0x100014fe4`, `0x100015238`). A host must therefore pair again after the owner changes the passcode. The default of the feature flag is runtime state, and none of this was exercised on a phone.

Apple's host does the same. `_connect_to_port` (MD2 RVA `0xea690`) branches on the device's interface type: type 0 (the usbmux `ConnectionType` `Network`) calls `_AMDeviceConnectByAddressAndPort` (MD2 RVA `0xe80e0`), a plain `socket()` and blocking `connect()` to the device's `NetworkAddress`; otherwise `USBMuxConnectByPort`. The connect sends no wake, has no retry or timeout of its own and never looks the address up again; waking is a separate operation (section 5.4). CONFIRMED. An earlier version of this section gave `sub_e8830` and `0xe6280`, read in MD; in MD2, `0xe6280` is a pairing-record function. No separate Windows service sits in the Wi-Fi data path. NOT FOUND otherwise.

### 5.2 Finding the phone: Bonjour and the authTag

CONFIRMED. The phone advertises `_apple-mobdev2._tcp`:

```
instance : <private-wifi-mac>@<ipv6-link-local>-supportsRP-26
port     : 32498
host     : <device-name>.local
TXT      : identifier=<UUID>, authTag=<...>, authTag#1=<...>
```

- The MAC in the instance name is the phone's private (per-network) Wi-Fi address, not the pairing record's `WiFiMACAddress` (the hardware address). Matching by the hardware MAC, as older tools do, finds nothing. The private address can rotate; matching followed it. That MAC is also the one the phone's wake answers to (section 5.4).
- iOS 26.4 and later publish one `authTag` per paired host. The value is the base64 of the first 8 bytes of `HMAC-SHA256(key, identifier)` where `key = HKDF-SHA512(ikm = HostID, salt = "", info = "", L = 32)`. MobileDevice implements the check as `AMDIsTXTRecordForUDID`. On the test phone `authTag` matched this host's record and `authTag#1` belonged to another paired host.
- Port 32498 is not open. Lockdown is on 62078 regardless of the advertised port.
- A host browses with an in-process mDNS client (no avahi or system daemon is required), matches by authTag (falling back to the MAC for phones that predate per-host tags), and then confirms that a paired session reports the record's UDID before using the address.

**What the phone publishes** (CONFIRMED static, `lockdownd` of iOS 27.2). `lockdownd` does not call `DNSServiceRegister`. It hands launchd a registration event (`com.apple.bonjour.registration`, name `LOCKDOWN.BONJOUR`, at `0x100004ae8`) whose dictionary the phone's Bonjour daemon registers (INFERRED: that daemon was not read). The dictionary holds:

- flags 0 and interface 0 (any);
- port 32498, a constant (`0x100004a84`). `lockdownd` listens only on 62078, and 32498 was found closed (above);
- the type `_apple-mobdev2._tcp` with one subtype per pair record: eight hex digits of zlib's `adler32` over that host's `SystemBUID`, started from 0 instead of the usual 1 (`copy_mdns_service_string`, `0x100028eb4`). With no pair record there is no type, and nothing is registered;
- the TXT record (`build_bonjour_TXTRecord`, `0x100004c84`), only while the feature flag `MobileLockdown/EnablePrivatizedBonjourAdvertisement` is on. Its `identifier` is a new random UUID each time the record is built, so it changes at every registration (section 5.3) and a host must not keep it. There is one `authTag` per pair record;
- the instance name (`update_bonjour_service_instance_name`, `0x100009b58`): `<mac>@<ipv6>-supportsRP-<n>` when remote pairing is enabled, where `n` is the RemotePairing wire protocol version (26 here, not the iOS major version), and `<mac>@<ipv6>` otherwise. `lockdownd` also stores the name as `InstanceName`, and the full service name as `BonjourFullServiceName`, in `com.apple.mobile.wireless_lockdown`.

The IPv6 address in the name is not the interface's. `createV6Address` (`0x1000096f0`) derives it from the MAC as a modified EUI-64 link-local address: `fe80::`, the MAC's first byte with bit `0x02` flipped, the next two bytes, `ff:fe`, and the last three. INFERRED: iOS gives its real link-local address another interface identifier, which would explain why a datagram to the name's address got no neighbour answer (section 5.4). The MAC comes from two places: when `lockdownd` starts it makes up a random locally administered MAC (`initialize_wifi_syncing`, `0x100009890`), and at each Wi-Fi link-up it takes the MAC of the Wi-Fi interface (`wifi_link_up_callback`, `0x100026700`), which is the private address on that network. In every observation the name carried the private address. The pairing service `_apple-pairable._tcp` is registered the same way, under the same name and port, and only while `EnableWifiPairing` is true.

**How Apple's host browses** (CONFIRMED static, MUX2; IMUX has the same code). MUX2 browses `_apple-mobdev._tcp` and `_apple-mobdev2._tcp,<checksum>`, where the checksum is the same `adler32` over its own `SystemBUID`, so the second browse hears only phones paired with it. Both browses use flags 0 and every interface (`USBMuxBonjourDeviceListenerCreate`, `0x19e08`). A third browse, for `_apple-pairable._tcp`, depends on a byte that nothing writes, so it never runs. For each new instance MUX2 resolves the name (flags 0, `0x1ac7e`) and then asks for its IPv4 and IPv6 addresses (`DNSServiceGetAddrInfo`, protocol 3, `0x1b2c1`), each step with a 30 s limit. The address callback (`0x1b55c`) replaces the port with 62078 and takes the MAC as the text before the `@` of the instance name. It matches a pairing record first by `AMDIsTXTRecordForUDID` (the authTag) and then by that MAC against the record's `WiFiMACAddress` (`0x1cadc`). It probes the address with a non-blocking TCP connect, which fails only on a local error: one SYN, not a wake. The first address that passes wins, IPv4 or IPv6. Before it tells any client that the phone has attached, MUX2 connects to Lockdown, starts a session and starts the heartbeat service (`HandleDeviceAttach`, `0xdcac`; `start_heartbeat`, `0x14e34`), and it ignores the phone if either fails. It sends no wake: it relies on the phone being awake when its announcement arrives. Section 5.9 describes what MUX2 keeps afterwards.

### 5.3 A locked phone sleeps within seconds

CONFIRMED. With the phone locked, it answered for a few minutes after it was locked, then stopped answering ping, Bonjour and TCP SYNs to 62078 (15 s timeouts). Its radio answers broadcast ARP late or not at all, so a sweep of the subnet does not find a sleeping phone reliably; an earlier version of this section said it still answered ARP. A sweep of a /24 with ordinary sockets missed it: the phone answered ARP late (once after 3.3 s) or not within 9 s, and Linux dropped the failed neighbour entries during the sweep (by default it prunes its neighbour table once it holds more than 128 entries), so a late answer was lost. A 60 s reachability log over several hours showed it asleep in every sample not caused by an experiment.

CONFIRMED (static, `lockdownd` of iOS 27.2). `lockdownd` withdraws its `_apple-mobdev2._tcp` and `_apple-pairable._tcp` services when the system is about to sleep and registers them again, with a new `identifier`, once it has woken (`_sleep_wake_notification_callback`, `0x1000050d8`; withdrawal at `0x1000051ac`, registration at `0x1000052e8`). It keeps its wake-on-wireless registration across sleep (section 5.4). It registers again only while `EnableWifiDebugging` or `EnableWifiConnections` is true; without either, the phone neither advertises nor registers for wake at all. Losing the Wi-Fi link does not withdraw the service ("WiFi link down; keeping Bonjour advertisement active.", `0x1000267b4`). A host with an open session can make it register both services again, with a new `identifier`, by reading the key `reset_adverts` of `com.apple.mobile.wireless_lockdown` (`0x10001d828`). A host therefore finds a sleeping phone by Bonjour only after it has woken it.

INFERRED from the open-source mDNSResponder (the phone's own Bonjour daemon was not read). iOS builds have no Bonjour Sleep Proxy client (`MDNSRESPONDER_SUPPORTS_COMMON_SPS_CLIENT` is 0 for iOS in `mDNSShared/mDNSFeatures.h`). When the phone sleeps, its daemon sends goodbyes for all its records instead of handing them to a proxy, so a Sleep Proxy on the network does nothing for an iPhone. On waking it probes and announces its records again, within about 1 to 3 s. Neither `lockdownd` nor that daemon sets up ARP or neighbour answers for sleep; the late ARP answers come from the Wi-Fi firmware.

### 5.4 What wakes it

CONFIRMED. Each unicast and broadcast trial waited until ping stopped, sent one datagram and timed the first reply. Each multicast trial (iOS 27.2.1) waited until Lockdown on 62078 had stopped answering and then stayed silent through a control period, sent one burst on the Wi-Fi interface and timed Lockdown's first answer.

| Datagram | Woke |
| --- | --- |
| Magic packet (private MAC), UDP 9, unicast to its IP | yes, 1.4 s |
| Magic packet (private MAC), UDP 9, subnet broadcast | no (20 s) |
| Magic packet (hardware MAC), UDP 9, unicast | yes, 1.0 s |
| `hello` x 20, UDP 9, unicast | yes, 1.0 s |
| Magic packet (hardware MAC), UDP 7, unicast | yes, 1.4 s |
| `hello` x 20, UDP 7, unicast | yes, 1.0 s |
| `hello` x 20, UDP 40000, unicast | no |
| Magic packet (hardware MAC), UDP 40000, unicast | no |
| TCP SYN to 62078 (repeated) | no |
| Magic packet (MAC from its Bonjour name), UDP 9, multicast to 224.0.0.251, 18 packets 100 ms apart | yes, about 2 s |
| Same burst, hardware MAC (the pairing record's `WiFiMACAddress`) | no (20 s) |
| Same burst, a made-up MAC | no (20 s) |
| A datagram to UDP 9 at the IPv6 link-local address in its Bonjour name | no: no neighbour answer (15 s) |

The radio wakes the system for any unicast datagram to the echo or discard port, whatever it carries, and for a magic packet multicast to 224.0.0.251:9 that carries the MAC the phone uses on this network now: the one before the `@` of its Bonjour instance name (section 5.2). A subnet broadcast, other ports, a multicast magic packet for any other MAC and a TCP connection attempt do not wake it. The multicast wake needs no address, and it wakes only the phone whose MAC it carries. A phone woken by the burst alone, with no address known to the host, answered Bonjour about a second after the burst. The IPv6 address in the name is not one the phone answers at (section 5.2).

**Why.** The `lockdownd` parts are CONFIRMED static (iOS 27.2). The kernel's rules come from XNU's open source, not from the phone's kernel.

- A TCP SYN to 62078 is meant not to wake the phone. `lockdownd` sets `SO_NOWAKEFROMSLEEP` on its listening and accepted sockets (`_disable_wake_from_sleep`, `0x100010a04`; `setsockopt` at `0x100025a90`). XNU leaves such sockets out of the list of ports that a Wi-Fi driver waking on unicast traffic may let through (`bsd/netinet/in_pcblist.c`, `ifnet_get_local_ports` in `bsd/net/kpi_interface.h`). A SYN the host retransmits after a wake is accepted.
- XNU wakes fully from low-power mode for a UDP datagram that carries six `0xFF` bytes and then the receiving interface's current link-layer address 16 times, whatever its port (`packet_has_magic_pattern`, `bsd/netinet/udp_usrreq.c`). INFERRED: the multicast trials fit a match on the address the interface uses now (the private MAC woke the phone, the hardware MAC did not). The Wi-Fi firmware's own wake filters were not read.
- Why any unicast datagram to UDP 7 or 9 wakes it was not found. No launchd entry on the phone declares a socket on those ports, and XNU has no rule for them. When `lockdownd` registers its service it asks wifid to turn on the chip's wake-on-wireless mode (`WiFiManagerClientSetWoWState(client, 1)`, `0x100004968`, log "Registered WOL."). INFERRED: wifid programs a pattern for those ports. OPEN.
- After a wake by a Wi-Fi packet, `lockdownd` reads the packet the driver kept (`IO80211InterfaceWoWWakeUpData` of `AppleBCMWLANCore`; inlined in `0x1000050d8`, `0x100005388` to `0x100005930`). If it is a frame of ethertype `0x0842`, or a UDP datagram to any port, whose 96 bytes after the first six of the payload are 16 copies of the phone's `WifiAddressData` (the pattern is built once from the MobileGestalt answer of that name, `0x10000d5c8`; INFERRED: the hardware address, because the pattern is not rebuilt at a Wi-Fi link-up and MobileGestalt was not read), and it arrived within 2 s, `lockdownd` holds a `PreventUserIdleSystemSleep` assertion named `com.apple.mobile.lockdownd.wake-on-wlan` for 30 s. The phone stayed awake only 2 to 5 s after the wakes measured in section 5.5. Whether any of those packets qualified, and whether this path acts as read, is OPEN.

**Apple's wake** (CONFIRMED static, MDNS). The multicast row is Apple's design. MDNS takes the MAC before the `@` of the instance name, builds a 102-byte magic packet (six `0xFF` bytes, then the MAC 16 times) and sends it to 224.0.0.251, UDP port 9, 18 times 100 ms apart, from a socket on which it sets neither an interface nor a TTL (builder `0x4b930`, length, count and interval at `0x4ba8b` to `0x4baaf`; sender thread `0x48590`). It ignores the IPv6 address after the `@`. It sends one such burst with each of the first three SRV queries of a resolve that asks for a wake (`kDNSServiceFlagsWakeOnResolve`), so the bursts overlap. CONFIRMED static (MDNS) for the spacing: a new question starts with an interval of one third of a second (`0x1800153a0`) that triples with every send unless the question reached its answer threshold (`0x18001a1c0`), and the same function calls the wake sender once per send of a question that carries a wake count, counting down from three (the count is set in `0x1800153a0`, the call is made in `0x18001a1c0`). The three SRV queries therefore leave about 1.0 s and 3.0 s apart. INFERRED from the open-source mDNSResponder: the first leaves about 0.1 s after the resolve starts, so the queries leave at about 0.1 s, 1.1 s and 4.1 s and up to 54 datagrams leave in about 6 s. The delay of the first send was not read in MDNS.

- MDNS reads the name in `mDNSSendWakeOnResolve` (`0x25367` to `0x254ac`). It takes the first label and stops at its first `@`. It needs exactly five colons before the `@`, at most 17 characters of MAC and at most 46 characters after the `@`; otherwise it logs "Malformed" and sends nothing. The text after the `@`, the `-supportsRP-26` suffix included, only counts toward that length.
- Only the SRV question of the resolve carries the flag (`0x42997`). Its count of three wakes is set when the question starts (`0x1550d`), and the cached SRV record of the name is purged first, so the query always goes on the wire.
- A wake resolve must name an interface: in the open-source code the client library and the responder both refuse one on any interface (`dnssd_clientstub.c`, `mDNS.c`).
- MDNS cannot send raw frames: its raw-packet function returns at once (`0x4b630`). Its Sleep Proxy client serves the PC's own sleep. INFERRED from its only caller, which runs when the PC sleeps: it offers no Sleep Proxy service.
- Apple's open-source macOS code answers the same resolve with a different wake: a raw Ethernet frame of ethertype `0x0842`, carrying six `0xFF` bytes, the MAC 16 times and six zero bytes, sent through BPF once to the MAC and once to the broadcast address (`SendWakeupPacket`, `mDNSMacOSX/helper.c`). It uses no IP address either. A Linux host can send that frame only with `CAP_NET_RAW`. It was not tried on the phone.

**Apple's wake token** (CONFIRMED static, MD2 and AMP2). Apple's Windows host keeps no address for the phone it wakes. `AMDeviceCreateWakeupToken` (MD2 `0xddc70`) returns `{TokenVersionKey: 5, InterfaceIndexKey, FullServiceNameKey}`, where the full name is the phone's Bonjour full service name (`<instance>._apple-mobdev2._tcp.local.`; for a phone on USB, read from `BonjourFullServiceName` in `com.apple.mobile.wireless_lockdown`). AMP2 stores one token per UDID under the preference key `MobileDeviceWakeupTokens`. To wake the phone, `AMDeviceWakeupOperationSchedule` (MD2 `0xde540`) resolves that name with `DNSServiceResolve` and `kDNSServiceFlagsWakeOnResolve` (`0x40000`, at `0xde6df`), which makes Bonjour send the bursts above; the operation expires after 20 s. The phone's new address comes from the service it registers once awake, so a new DHCP address does not matter to Apple's host.

Where tokens come from and when they are used (CONFIRMED static, AMP2, MD2 and MD64):

- AMP2 makes a token when a phone that supports Wi-Fi is mounted, over whichever interface comes first, and only if Bonjour is available and the phone has no token yet (`sub_557f90`, `0x1405582d0` to `0x1405583c3`). It keeps the token in memory. It saves it under `MobileDeviceWakeupTokens` when the owner turns Wi-Fi syncing on and removes it when they turn it off (`sub_5c5e40`, `sub_5c6134`). Nothing refreshes a saved token. INFERRED: after the phone rotates its private Wi-Fi address, Apple's saved token no longer wakes it either.
- The name in the token comes from MUX2's record of a Wi-Fi phone (its `EscapedFullServiceName` without the backslashes) or, for a phone on USB, from Lockdown. A token made over USB has interface index 0. A wake resolve on any interface is refused, so the operation then runs one resolve for each interface index from 1 to 25 (MD2 `0xde807` to `0xde81f`).
- The operation reports the phone awake at the first answer to its resolve, when the phone answers the SRV query, not when a connection succeeds. After 20 s it reports that it expired (`0xdd960`, `0xdd7d0`).
- AMP2 wakes every saved token once when it starts, without waiting for the result (`sub_4b1154`, `sub_5c62e4`). It also wakes a phone that has gone when it takes the device lock for it, and waits up to 30 s for the wake and up to 60 s in all for the phone to attach ("support> attempting to wake disconnected device %@", `sub_559278`). That routine is the lock procedure in the table of device callbacks (`0x140b97500`, filled by `0x140559a00`), reached through the wrapper at `0x14055592c`. CONFIRMED static (AMP2): the first "retain" of a device takes the lock with the waiting flag set (`sub_14049030c`, call at `0x1404905a4`; logs "retain> %s (%u -> %u)" and "sync> retaining device"). Among its callers are the sync-start routine of section 7.9 (`0x140498568`), the sync task (`0x140571cb8`) and the handler of track-data and playlist messages (`0x1404a382c`). The handler of a device-mount event (`0x1404b0a5c`, call at `0x1404b0b24`) calls the wrapper without the waiting flag. It never wakes on a timer or before a connect. `AMDeviceWakeupUsingToken` is exported but nothing in the package calls it.
- iTunes had the same API: MD64's token and wake operation are the same code as MD2's (MD64 `0xddcc0` and `0xde590`). Which part of iTunes calls them was not read.

**What `rustunes` does.** Once a paired session has confirmed a phone, `rustunes` keeps its address and the MAC from its Bonjour instance name, per UDID. Before it browses Bonjour, it sends a unicast datagram to UDP 9 at the last address. While it browses, it sends Apple's three bursts for the kept MAC to 224.0.0.251:9, one copy on each IPv4 interface that is up, not loopback or point-to-point, and multicast-capable, with a TTL of 1, so a VPN that holds the default route does not take them. After a wake it browses for up to 10 s instead of 4 s. With no Bonjour answer it tries the last address, when exactly one paired phone has one. Every TCP connection repeats the unicast datagram each second until the phone accepts it (section 6.3). The limit: the wake needs the MAC the phone uses now. After the phone rotates its private Wi-Fi address, `rustunes` must see it awake once on that network, unlocked or reached by address, to learn the new MAC; the hardware MAC in the pairing record does not wake it.

### 5.5 It falls asleep again almost at once

CONFIRMED. After a wake the phone stays reachable for about 2 to 5 s (up to 11 s once), then sleeps.

- The heartbeat service sends `{Command: SleepyTime}` about 2 s after the heartbeat connects.
- When the phone sleeps it closes every open service connection. An AFC connection opened 0.3 s after a wake failed with EOF on its next request after 25 s idle, after 12 s idle with a wake datagram every second, and after 1 s with a request every second.
- Holding and answering a heartbeat connection does not prevent this. `SleepyTime` still came about 2 s after the wake and the AFC connection died with it.
- With a wake before every connection, short commands (a device query in 1.5 s with a known address and 6 s with Bonjour; a catalogue capture in 4 to 7 s, in 4 of 5 runs) fit in one window. A longer capture lost its AFC connection to a sleep.

### 5.6 Unlocked and locked observations

Unlocked phone, Auto-Lock set to Never, Wi-Fi:

- `assertion_agent` and `com.apple.atc` close on the first message when no heartbeat connection is open, locked or unlocked. The refusals seen on the locked phone were therefore not evidence about the lock. With a heartbeat open, `CommandCreateAssertion` (`AMDPowerAssertionTypeWirelessSync`, timeout 60.0, with a detail) is answered `{}` and the connection stays open.
- An ATC `Ping` is answered with `Pong` and `SyncAllowed`.
- Reading the library catalogue (399 tracks) took 17 s; a dry-run comparison of 399 local files took 144 s; a full read-back of all 398 covers was stopped at cover 308 after 167 s, against about 6 s over USB. The cost was one wake, TCP connection and TLS handshake per cover at about 84 ms ping RTT.

Locked phone, unplugged, on Wi-Fi:

- Keep-awake works. With the heartbeat answered and the assertion `AMDPowerAssertionTypeWirelessSync` active, the locked phone stayed awake with AFC working for 3 minutes in a probe, and for a 287 s verification run. See section 6.
- `heartbeatd` keys host watchers by the pairing HostID. A second process from the same host replaces the first one's heartbeat (log: "Replacing old hostWatcher"). Two programs from one host must not use the phone at once.
- A decided sleep cannot be stopped (section 6.3).
- Timings on the locked phone over Wi-Fi: catalogue capture 29 to 48 s, verification 287 s (about 6 s over USB, which is about 60 ms per AFC round trip), a one-track insert with cover 80 s, a one-track delete 94 s.

### 5.7 Other effects of a phone restart or a wedge

- CONFIRMED. A phone restart deletes the `Airlock` staging folders (section 7.5). The first insert after a restart found "required directory absent". A client must accept the staging folders as absent and create them before the first upload.
- CONFIRMED. A dropped AFC connection (phone slept) must be recognised as such. Wrapping copy errors into text hid this once. A read-only capture can be retried; a write cannot be replayed blindly.
- CONFIRMED. `afcd` can wedge (section 9).

### 5.8 How the phone wakes a host

Sections 5.1 to 5.7 are about a host that reaches a phone. Apple's automatic Wi-Fi sync also needs the reverse: the phone telling a sleeping or idle host that it is there. This was read in code only; none of it was observed.

**The host's side** (CONFIRMED static, AMP2, AT2 and MD2). When the owner turns "Sync over Wi-Fi" on, Apple's host writes through lockdown:

| Domain and key | Value |
| --- | --- |
| `com.apple.iTunes` / `WiFiSyncingUserIDs` | Array of host user IDs as 16 hex digits. The host adds its own (`0x1405c5048`). |
| `com.apple.iTunes` / `WiFiSyncingLibraries` | `{<LibraryID>: {SyncedDataclasses: [...], SyncedAssetTypes: [...]}}` (`0x1405c5ba8`). The key is the `LibraryID` of `HostInfo` (chapter 02, section 7.2). |
| `com.apple.mobile.wireless_lockdown` / `WirelessBuddyID` | An ID the host generated once and keeps in its own preferences (`AMDeviceSetWirelessBuddyFlags`, MD2 `0x1800ef3ea`). MD2 creates it when the host preference `com.apple.iTunes` / `WirelessBuddyID` is absent: four `rand()` values written with `%d%d%d%d`, after `srand` with the time and the process ID (`0x1801100f0`). |
| `com.apple.mobile.wireless_lockdown` / `EnableWifiConnections` | `true`, by the same call. |

The call first requires `SupportsWifiSyncing` to be true. Turning the switch off removes the keys. The host also advertises a Bonjour service `_atc._tcp` whose TXT record holds `libid`, its `LibraryID` (AT2, "Advertising wake service for libraryIdentifier"). None of these keys is needed for a host that opens the session itself (section 5.1).

**The phone's side** (CONFIRMED static, iOS 27.2; none of it was observed):

1. `atc` keeps one record per `LibraryID` under `Hosts` in its defaults (chapter 09, section 6.4). The record's `Wakeable` flag is copied from the `HostInfo` of the host's last `RequestingSync` or `HostInfo` message (`0x22b78a95c`), and removed when the host sent none.
2. On a power change, when the phone is charging, its network is reachable and the network type is Wi-Fi, `ATHostWakeupService` (`environmentMonitorDidChangePower:`, `0x22b7a0ca8`) browses `_atc._tcp` with `NSNetServiceBrowser` for 10 s (`sendWakeupToAllHostsWithCompletion:` `0x22b7a053c`, timeout `0xa` at `0x22b7a060c`; browser block `0x22b7945d8`). The service registers for power changes when `atc` has finished starting up, after the first unlock (`0x22b76e858`).
3. For each service found it reads `libid` and looks up `Hosts[libid]`. Only a host whose record has `Wakeable` true is woken (`0x22b7a0638`).
4. The wake is small (`0x22b7a09dc`). The phone posts the local notification `com.apple.atc.idlewake`, now and again after 5 s. It opens one TCP connection to the host's first address and closes it at once. The port it uses is not the one the host advertises: the code stores the 16-bit value `0x01BB` in the port field of the address (`0x22b7a09dc`), so the bytes on the wire are `BB 01`, which is port 47873 (`0x01BB` itself is 443, so a missing byte swap is possible; the code does not show which was meant). Its log lines are "Connected to host, closing." and "failed to connect to host wakeup listener - hope its ok".

The connection carries nothing. The host must then open lockdown and `com.apple.atc` itself, as in section 5.1. The phone does not start a sync session on its own account (chapter 02, section 7.4). CONFIRMED static (AT2): Apple's host advertises `_atc._tcp` with the port of a socket it binds to an ephemeral port and puts in `listen` with a backlog of zero (`ATHostAdvertiserStartWakeupService`, `0x18002f640`; thread `0x18002f620`). It never accepts on it, so the phone's connection reaches a closed or idle port. Apple's host also watches for the notification `com.apple.atc.idlewake` through the notification proxy of a phone it has attached (observer `ATHostDeviceNotificationObserverCreate` `0x180032130`, created by the message link at `0x180032dc0`; callback `0x180032bb0`); on it the message link opens the ATC socket if the phone is attached (`0x180032ab0`). INFERRED: the phone's connection is only a nudge for the network stack of a sleeping host, and the notification is what reaches a host that has the phone open. Neither was observed.

Consequences for a client that is not Apple's:

- A host that never sends `Wakeable` is never looked for. `rustunes` sends no such key.
- A host that wants to be woken needs a stable `LibraryID`, `Wakeable: true` in `HostInfo` and a Bonjour `_atc._tcp` service with that `libid`. Whether it needs a listener on the port is OPEN: the phone ignores the advertised port and does not read the reply, and its connect may fail ("hope its ok").
- Whether the lockdown keys above are also needed is OPEN, narrowed: `lockdownd` holds them in its generic store and has no code that reads `WiFiSyncingUserIDs`, `WiFiSyncingLibraries` or `WirelessBuddyID`; none of `atc`, AirTrafficDevice, AirTraffic or ATFoundation names them (nine iOS 27.2 binaries searched, other phone processes not). A reader in another process cannot be excluded. `lockdownd` does have its own gate: the three `EnableWifi*` keys of section 5.1.
- OPEN, narrowed: whether the power change that starts `atc` also delivers the callback of step 2. `ATHostWakeupService` registers as an observer of the environment monitor at the end of `atc` start-up (`0x22b76e858`). A power change before that is not delivered unless the monitor reports the current state on registration, and that is in a framework that was not lifted.

### 5.9 How Apple's host keeps track of a Wi-Fi phone

CONFIRMED static, MUX2. IMUX has the same functions, instruction for instruction (for example `networkDeviceCallback` at MUX2 `0x1cee8` and IMUX `0x1bf3c`). Section 5.2 describes how MUX2 finds a phone and attaches it.

**What it keeps.** For each Wi-Fi phone: its full service name, its UDID, one socket address (IPv4 or IPv6) with port 62078, the interface index and a flag for `SupportsSleepyTime`. The MAC and the TXT record stay with the Bonjour listener. MUX2 keeps no list of addresses and saves nothing about network phones: its registry key holds only logging settings, and the pairing records hold the hardware `WiFiMACAddress` and no address.

**The heartbeat.** Each message on `com.apple.mobile.heartbeat` is a 4-byte big-endian length followed by a binary plist (`_handle_msg`, `0x144a8`).

| The phone sends | The host |
| --- | --- |
| `{Command: Marco, Interval: N, SupportsSleepyTime: true}` | answers `{Command: Polo}`, sets its watchdog to 2 × N seconds (30 s before the first `Marco`) and records `SupportsSleepyTime` |
| `{Command: SleepyTime}` | answers `{Command: NightNight}`; once that is sent, it stops the heartbeat and closes the phone, so its clients see it detach |

Over USB the heartbeat runs only when the host preference `com.apple.usbmuxd` / `USBHeartbeat` is true.

**When it lets a phone go.**

1. The heartbeat fails: the watchdog expires, or a read or a send fails (`_heartbeat_failed`, `0x14a84`). MUX2 asks Bonjour to reconfirm the phone's TXT record and detaches the phone. The reconfirm passes a record of one zero byte (`USBMuxBonjourDeviceReconfirm`, `0x1d9fc`). CONFIRMED static (MDNS): the handler of `DNSServiceReconfirmRecord` calls `mDNS_ReconfirmByValue` (`0x180028630`), which looks for a cached record with the same name, type, class and data (`0x180013bd0`) and returns "no such record" when there is none; only a match is reconfirmed. The TXT record of a real phone is longer than one zero byte, so the call does nothing for it.
2. The phone says `SleepyTime` (above).
3. The phone's Bonjour record goes away, unless the phone said `SupportsSleepyTime`. MUX2 then logs "Ignoring bonjour detach because device (%lu) supports SleepyTime", keeps the phone and leaves the decision to the heartbeat.
4. Its pairing record is removed. MUX2 checks the records when a client asks it to save or delete one, not when the files change (`CheckForChangedPairingRecords`, `0x1db84`).

**A changed address.** MUX2 never updates an address in place. A second Bonjour answer for a name that is already attached is ignored ("... already attached as %@. Ignoring bonjour add event.", `0x1cfb8`), and the same name on another interface first detaches the old one. A client's connect goes to the stored address with no wake, no retry and no new lookup (`MuxNetworkInitiateConnect`, `0x124a8`). A new address comes only from a fresh Bonjour answer after the phone was let go, which for a sleeping phone means after a wake (section 5.4). MUX2 cannot send a wake or ARP itself: it imports no `sendto` and no IP helper functions.

**iTunes and Apple Devices.** IMUX is the same mux built as a Windows service, where MUX2 runs as a process. IMUX loads the system's Bonjour for Windows, while Apple Devices ships its own (MDNS). The differences found are in how each is hosted and how it logs power events, not in discovery, the heartbeat or the wake.

**`rustunes`** answers each `Marco` with `Polo`, but takes `SleepyTime` as the end of the heartbeat and sends no `NightNight`. Whether the phone treats a host that does not answer differently is OPEN (section 12). It looks the phone up again for each command (section 5.4) and keeps none of MUX2's attach state.

## 6. Keeping a Wi-Fi phone awake

### 6.1 What Apple's host does

CONFIRMED (static analysis of MD, AMP, AT). Apple Devices takes two kinds of assertion during Wi-Fi sync:

1. `AMDevicePowerAssertionCreate` (MD). The host connects, starts a session, starts `com.apple.mobile.assertion_agent` and sends a plist:

   ```
   {CommandKey: CommandCreateAssertion,
    AssertionTypeKey: ..., AssertionNameKey: ...,
    AssertionTimeoutKey: ..., AssertionDetailKey: ...}
   ```

   AMP uses type `AMDPowerAssertionTypeWirelessSync` for the Wi-Fi interface and refreshes it on a timer (`powerAssertionTimerRef`, `powerAssertionRefreshing`). The only call site of the import is `sub_5c6918` (call at `0x1405c6b6c`, AMP).
2. `ATHostConnectionSendPowerAssertion` (AT RVA `0x31b80`). An ATC message on the sync connection: `{Command: PowerAssertion, Session: <current>, Params: {Enabled: <bool>}}`. The host logs "airtraffic> sending PowerAssertion %s".

Apart from the assertion and the heartbeat, no keep-alive traffic or timer whose purpose is to keep the radio awake was found (NOT FOUND). The ATC link has its own `Ping` every 15 s and its own idle limit (45 s of silence, longer or none for a host with `LocalCloudSupport`); they act on the ATC session, not the radio (chapter 02, sections 5.4 and 14.3). The data path simply keeps the connections busy during a copy.

### 6.2 What the phone accepted

CONFIRMED.

| Attempt | Result |
| --- | --- |
| `assertion_agent` `CommandCreateAssertion`, no heartbeat open, any of types `PreventSystemSleep`, `PreventUserIdleSystemSleep`, `AMDPowerAssertionTypeWirelessSync`; XML or binary plist; integer or real timeout; with or without detail | connection closed on every variant (locked phone, awake at the time) |
| Same, with a heartbeat connection open (unlocked, then locked) | answered `{}`, connection stays open |
| `com.apple.atc` `Ping`, no heartbeat open | connection closed immediately after the first `Ping`, with or without a following `PowerAssertion` (while the phone still answered ping for 11 s) |
| `com.apple.atc` `Ping`, heartbeat open (unlocked) | `Pong`, `Capabilities`, `SyncAllowed` |

The refusals of both services on the locked phone came from the missing heartbeat, not from the lock.

CONFIRMED (static, `lockdownd` of iOS 27.2). For each Wi-Fi client it accepts, `lockdownd` holds a `PreventUserIdleSystemSleep` assertion named `com.apple.mobile.lockdownd.active-connection` ("Servicing a host-side client.") while that connection lasts (`handle_connection_async`, `0x100026bdc`, call at `0x100026e20`). It takes none around sleep. Neither `lockdownd` nor `atc` sends `SleepyTime`: the heartbeat service is `heartbeatd`, which was not read.

### 6.3 How the keep-awake works in practice

CONFIRMED.

- The assertion `AMDPowerAssertionTypeWirelessSync` with a 60 s timeout, renewed every 20 s, kept a locked phone awake for the longest run (287 s). `assertion_agent` answers one command per connection; a second command closes the connection. Each renewal is therefore a new connection, and the previous one closes only after its successor is open.
- A sleep that is already decided cannot be cancelled. About 1.4 s after a wake with no assertion, the phone's idle timer runs out (log: "PMRD: sleep reason Idle Sleep", `kIOMessageCanSystemSleep`). An assertion created after that point does not stop the sleep. About 5 s later `heartbeatd` sends `SleepyTime` (on WillSleep) and every connection closes. This killed a command that started just as another one exited.
- Mitigation that worked: after taking the assertion, watch the heartbeat for 6 s. If `SleepyTime` arrives, let the phone sleep, wake it again and take the assertion again (up to three times), and repeat the wake datagram every second while connecting. Six back-to-back library captures then passed.
- The watch must come first. Deferring it until just before the first write, so that read-only work could start at once, failed: a command started right after another found the phone had already decided to sleep, and lost its connections. Taking the phone, then watching for 6 s, stays.
- Whether the ATC `PowerAssertion {Enabled: true}` message alone keeps a locked phone awake for a whole sync is OPEN, narrowed by the phone's code. The power assertion through `assertion_agent` is what was shown to work. No string constant `PowerAssertion` occurs in any of the nine iOS 27.2 binaries read (chapter 09, section 13.1), so no handler is registered for that message name: the legacy message link looks the name up in its handler table, calls nothing if it is absent, and only notes the time of last activity (`-[ATLegacyMessageLink socket:hasDataAvailable:length:]`, `0x22b7a3cc0`). NOT FOUND, not proof: another process could handle it. What does hold a power assertion is an open ATC socket itself: `-[ATSocket open]` (`0x22b594980`, ATFoundation) calls `CPSetPowerAssertionWithIdentifier` and takes an `MSVTaskAssertion`, and the close path releases them. Which kind of assertion that is, and whether it keeps a locked phone awake, was not read and needs a phone.

## 7. How Apple's host moves files (AFC)

All of this section is static analysis of AMP 1.6.4.90 and MD unless marked otherwise. The AFC protocol header magic is `CFA6LPAA`; the packet number is at header +0x18 and the packet type at +0x20.

### 7.1 Summary

1. Apple does not pipeline AFC. A per-connection in-flight limit (`MaxOperations`) is initialised to 1 and has no setter. Replies are matched first-in-first-out.
2. Apple uses large requests. One AFC read or write packet carries up to 1 MiB.
3. Over Wi-Fi Apple opens two AFC connections per device: one for metadata operations and one for file data. Over USB it opens one.
4. File copy is double-buffered by a reader thread and a writer thread (three buffers of at least 1 MiB). Files are copied one after another.
5. No read-back or hashing after a copy was found in the copy path.
6. No Wi-Fi socket tuning was found beyond socket timeouts and `TCP_NODELAY`.

The speed over Wi-Fi therefore comes from fewer, larger round trips plus a second connection, not from deeper pipelining or socket options. With a measured idle RTT of about 22 ms, a lock-step ceiling is 64 KiB / 22 ms = about 3 MB/s versus 1 MiB / 22 ms = about 46 MB/s.

### 7.2 Bulk I/O sizes (Q1)

CONFIRMED.

| Item | Value | Where |
| --- | --- | --- |
| FS block size default | `0x100000` (1 MiB) at connection object `+0x60` | `AFCConnectionCreate`, MD RVA `0x1149d0` (`0x180114b1b`) |
| Socket block size default | `0x100000` at `+0x68` | `0x180114b41` |
| IO timeout default | `0x3c` (60 s) at `+0x70` | `0x180114b72` |
| `MaxOperations` | `1` at `+0x78` | `0x180114b7a` |
| Maximum packet length accepted | below `0x100000000` ("Implausible packet length") | `AFCValidateHeader`, MD RVA `0x11a810` (`0x18011a9b3`) |

- `AFCConnectionGetFSBlockSize` is MD RVA `0x111550`, `AFCConnectionGetSocketBlockSize` `0x111560`, `AFCConnectionGetIOTimeout` `0x114c60`.
- No splitting happens at packet level. `AFCFileRefRead` (MD RVA `0x111fd0`) builds one read operation (packet type `0xf`, header `0x38`) for the whole requested length. `AFCFileRefWrite` (RVA `0x1124e0`) wraps the caller's whole buffer in a no-copy CFData and builds one write operation (packet type `0x10`, header `0x30`). One call is one AFC packet.
- Splitting happens only at the socket or TLS write. `AFCSendData` (RVA `0x11c580`) loops `send = min(AFCConnectionGetSocketBlockSize, remaining)` into `sub_11be10`, which calls `SSL_write` on the connection's TLS object (`conn+0xd8`) or `send` if there is none. `AFCReadData` (RVA `0x11c240`) does the same with `SSL_read` or `recv`.
- Header and body are separate writes above 8 KiB. `AFCSendPacket` (RVA `0x11a2c0`) coalesces header and payload into one `0x2000`-byte buffer only when their sum is at most `0x2000` (`0x18011a320`); otherwise it calls `AFCSendHeader` then `AFCSendData`.
- Chunk size chosen by Apple's own callers is 1 MiB:
  - `AMDeviceCopyFile` (MD `sub_eeb80`): `malloc(0x100000)` (`0x1800eed00`), `ReadFile` up to `0x100000`, `AFCFileRefWrite` (`0x1800eedc2`).
  - `unzip_and_transfer` (MD `sub_f65c0`): same (`0x1800f664d`, `0x1800f6aca`).
  - AMP, the track copy engine: the I/O size comes from the volume's `maxIOSize`. `sub_5adf30` (strings "afcVolumeInfo != nullptr", "volumeInfo->maxIOSize != 0") stores `AFCConnectionGetFSBlockSize` (0x100000) at `[volume+0x298]` (`0x1405ae0c5`, `0x1405ae0cb`) and falls back to `0x200000` if it was 0 (`0x1405ae10e`). The copy engine setup `sub_6b1ea0` (strings "bufferSize > 0", "bufferData->maxReadSize != 0", "bufferData->maxWriteSize != 0") reads read size from the source volume and write size from the destination volume (`0x1406b1f7d` to `0x1406b1f9b`), allocates buffers of `max(read, write)` bytes (`0x1406b1fa8`) and defaults either size to `0x10000` only if it is zero (`0x1406b209b`, `0x1406b20ec`). The reader task `sub_6b15bc` reads `min(maxReadSize, remaining)` per call; the writer task `sub_6b1b98` writes `min(maxWriteSize, remaining)` per call. Because the destination is an AFC volume, each AFC write is up to 1 MiB.
- Nothing changes the 1 MiB defaults. `AFCConnectionSetFSBlockSize` and `AFCConnectionSetSocketBlockSize` (RVA `0x1115b0`, `0x1115d0`) send AFC packets `0x19` and `0x1a` and update the fields on success, but no caller exists in MD, and AMP and AT do not import them.

CONFIRMED in the newer package (MD2 and AMP2, read in decompiled C): `AFCConnectionCreate` (MD2 `0x180117150`) sets the two block sizes to `0x100000`, the IO timeout to `0x3c` and `MaxOperations` to 1; `AFCValidateHeader` (`0x18011cf90`) rejects lengths from `0x100000000`; `AFCSendPacket` (`0x18011ca40`) joins header and body only up to `0x2000` bytes; `AFCFileRefWrite` (`0x180114c60`) wraps the whole buffer in one write. AMP2 stores `AFCConnectionGetFSBlockSize` as the volume's maximum I/O size and falls back to `0x200000` (`0x1405ae0b4`), and the copy engine allocates three buffers of the larger of the read and write sizes (`0x1406b1ffc`), as above. In MD2, AMP2 and AT2 nothing calls `AFCConnectionSetFSBlockSize` (`0x180113d30`) or `AFCConnectionSetSocketBlockSize` (`0x180113d50`) (a search of the decompiled C for both names). INFERRED: the source volume's read chunk was not traced; it only affects local disk reads. The phone-side cap on a request is in `afcd`, which was not lifted. It was settled by measurement: the phone accepted 1 MiB writes in the restore runs of section 10.

### 7.3 Pipelining and concurrency inside AFC (Q2)

CONFIRMED.

- There is a queue and packet numbering, but the in-flight depth is 1. `AFCConnectionSubmitOperation` (MD RVA `0x115310`) appends to the pending array (`conn+0xa0`). `__AFCConnectionPerformOperationCallBack` (RVA `0x113b70`) sends pending operations only while the in-flight array (`conn+0xa8`) is shorter than `MaxOperations`:

  ```
  180113bb7: call CFArrayGetCount            ; in-flight array
  180113bbd: movsxd rcx,[rbx+0x78]           ; MaxOperations
  180113bc1: cmp rax,rcx
  180113bc4: jge 0x180113cda                 ; stop sending when full
  ```

- `+0x78` is written in exactly one place (`AFCConnectionCreate`, `0x180114b7a`, value 1). No exported setter exists (the `AFCConnectionSet*` exports are Context, DisposeSecureContextOnInvalidate, FSBlockSize, FatalError, IOTimeout, SecureContext, SocketBlockSize, CallBack).
- `__AFCConnectionSendOperation` (RVA `0x114050`) stamps packets with a connection counter that increases by one per request (`0x1801140e2` to `0x1801140f1`).
- Replies are matched first-in-first-out, not by packet number. The socket callback (`sub_114270`) calls `sub_114810`, which takes index 0 of the in-flight array and removes it (`0x180114841`).
- The synchronous path is strictly lock-step: `AFCConnectionProcessOperation` (RVA `0x114d80`) takes the IO lock and does send then receive under it (`0x180114f27`, `0x180114f3f`) when the connection is not on a run loop.
- AMP schedules each AFC connection on its own thread named "AFCConnectionRunLoopThread" (`sub_5a3718`, `0x1405a39a4`). Several fibers can queue operations on one connection (`sub_5a6ebc`), but they go on the wire one at a time.

CONFIRMED in MD2: `__AFCConnectionPerformOperationCallBack` (`0x1801162f0`) sends a pending operation only while the in-flight array is shorter than the field that `AFCConnectionCreate` sets to 1, and the reply handler (`0x180115f50`) takes index 0 of the in-flight array and removes it, so replies are matched in order; the exports include no setter for that field. INFERRED: Apple's client has the hooks for depth greater than 1 and never enables them. Apple's host never tests whether `afcd` answers several outstanding requests on one connection. A Linux client did, for stats only: section 10.3.

### 7.4 Two AFC connections over Wi-Fi (Q3)

CONFIRMED.

- `sub_5a4dcc` (called from `sub_5a4730`, log string "created AFC connections %p, %p for %{public}s device %{public}@ (%p)") calls `AMDeviceGetInterfaceType` and computes the count as 2 if the type is 2, else 1 (`0x1405a4e02` to `0x1405a4e15`). Each iteration (`sub_5c2a08`) starts a new lockdown service `com.apple.afc` with `{CloseOnInvalidate: false}` (`AMDeviceSecureStartService` via `sub_5baa58`) and creates an AFC connection with its own TLS context. Each connection is a separate TCP and TLS session.
- Interface type 2 is Wi-Fi ("indirect/wifi"; type 1 is "direct/cable"; AT `sub_32330`, string "Device attached over %{public}s"). `AMDeviceGetInterfaceType` (MD RVA `0xebf10`) maps `device+0x30`: 0 to 2, 1 to 1, 2 to 3, 3 to 4. `AMDeviceCreateFromProperties` (MD RVA `0xeab30`) stores 1 when the usbmux `ConnectionType` is `USB` (`0x1800ead6b`) and 0 when it is `Network` (`0x1800eae5e`).
- Connection [0] carries metadata and connection [1] carries file data. `sub_5a3e3c(volumeInfo, useSecond)` returns `afcConnection[1]` if `useSecond` is set and it exists, else `[0]`. File open (`sub_5a88a4`, `AFCOperationCreateOpenFile` at `0x1405a8b89`) passes `useSecond = 1` (`0x1405a899d`), and the opened file keeps that connection for all reads, writes, seeks and the close (`0x1405a8abe`). Metadata operations pass 0: GetFileInfo (`sub_5a931c`), MakeDirectory (`sub_5a9b28`), SetModTime (`sub_5a9e7c`), RemovePath (`sub_5aa640`), Rename (`sub_5aae48`, `sub_5ab2c8`), LinkPath (`sub_5abbf0`), GetFileHash (`sub_5ac060`), GetFileHashWithRange (`sub_5ac3f8`), ReadDirectory (`sub_5acf38`), GetDeviceInfo (`sub_5adb54`). Over USB `afcConnection[1]` is null and everything shares connection [0].
- Consequence (INFERRED): a slow metadata exchange does not wait behind a 1 MiB data packet, and the reverse.

### 7.5 How audio and artwork are copied during a sync (Q3)

CONFIRMED unless marked.

- Copy driver. The "CopyFiles" worker `sub_228904` (strings "CopyFiles", "copy>  starting track 0x%16.16llx '%{public}s'", "copy> completed track ...", "perf> waiting for track ... to finish transcoding", "max-transcode-threads") is a single loop. It dequeues one work item (`0x140228b0e`), dispatches on the kind (TransferApplication, CopyGenericFile, CopyPromisedFile, CopyPromisedData, CopyIPodGame, or the track file item `sub_228630`) and runs it to completion before the next. `sub_228630` to `sub_225d30` hands the copy to a work thread and blocks on an event (`0x140225f85`). One file is copied at a time. Transcoding of later tracks runs in parallel.
- Per-file copy engine. `sub_6b03c4` (JRCopyFiles) to `sub_6b2248` to `sub_6b1ea0` creates two single-thread queues, allocates three buffers (`mov edi,0x3` at `0x1406b2011`), and queues all three to the reader. The reader task `sub_6b15bc` (set at `0x1406b2157`) fills a buffer from the source and queues the writer task `sub_6b1b98` on the other queue (`0x1406b1a94`), which writes it to the AFC file in chunks of `maxWriteSize` and re-queues the reader. While buffer A is being written over AFC, buffer B is being read from disk. The writer is one thread, so one AFC write is in flight.
- Writes are sequential `Write` packets. `sub_5a7c7c` (strings "positionMode == fsAtMark || positionMode == fsFromStart", "writeData != nullptr", "WriteAtPosition", "Write") uses `AFCFileDescriptorCreateWriteOperation` for "at mark" (`0x1405a7fd5`). For "from start" it uses `AFCFileDescriptorCreateWriteAtPositionOperation` (`0x1405a7e4a`) if the volume supports it, else a `SetPosition` operation followed by the write (two round trips). The support flag is a tri-state at `+0x4b3`.
- Operations per file: GetFileInfo collision checks (connection 0), open (connection 1), one write per at most 1 MiB, close (connection 1), `RenamePath` from the Airlock name to the bare AssetID (connection 0).
- Staging paths (transport view). The AFC copy destination is `Airlock/<Dataclass>/<AssetID>.<ext>`, for example `Airlock/Media/<AssetID>.m4a`, and artwork goes to `Airlock/Media/Artwork/<AssetID>` (resolver at AMP `0x46e954`). After the copy the host renames the file in the same folder to the bare AssetID (AFC RenamePath, `0x45bb8a`). The permanent path announced in `FileComplete` is `iTunes_Control/Music/Fnn/XXXX.ext`, with `nn` a folder index (default 50 folders, `F00` to `F49`) and `XXXX` four random uppercase letters. How the phone moves the file from `Airlock` to the permanent path is chapter 02's subject.
- AT has no direct AFC use: it imports no `AFC*` function. Its ATC socket (`sub_2fb50`, "ATHostAMDeviceSocket") reads with a `0x2800`-byte (10 KiB) buffer via `AMDServiceConnectionReceive` and writes whole messages with `AMDServiceConnectionSend` in a loop (`sub_2f990`).
- NOT FOUND: where the artwork copy differs from the audio copy. The same copy engine and the `CopyGenericFile` and `CopyPromisedData` kinds appear (`sub_22676c`, `sub_22661c`), but their callers were not traced. INFERRED: artwork takes the same two-connection path, since every AFC file open uses connection 1. The Windows-side read chunk size was not traced either.

### 7.6 Socket and transport tuning (Q4)

CONFIRMED.

- The Wi-Fi socket is a plain blocking `socket()` and `connect()` with no `setsockopt` in `_AMDeviceConnectByAddressAndPort`.
- `_apply_socket_timeouts` (MD `sub_e8740`) then sets `SO_SNDTIMEO` and `SO_RCVTIMEO` (level `0xffff`, options `0x1005`, `0x1006`) to `0x61a8` = 25,000 ms (`0x1800e8755`). It is called from `AMDeviceConnect` (lockdown, `0x1800e97fa`) and `AMDeviceSecureStartService` (services, `0x1800ed1f1`). AMP and AT import no `setsockopt`.
- AFC then sets `TCP_NODELAY` and non-blocking mode. `sub_11ba20` (called from `AFCConnectionCreate` at `0x180114aa3`) calls `setsockopt(IPPROTO_TCP, TCP_NODELAY, 1)` (`0x18011ba3d` to `0x18011ba5a`), `ioctlsocket(FIONBIO, 1)` (`0x18011ba65`), and sets `SO_SNDTIMEO` and `SO_RCVTIMEO` to the IO timeout (`0x18011ba85`, `0x18011bacd`). After that all AFC I/O is non-blocking with `select()` waits (`sub_11c0b0`, 60 s) and EWOULDBLOCK (`0x2733`) retry loops (`0x18011c03d`).
- No `SO_SNDBUF`, `SO_RCVBUF` or `SO_KEEPALIVE` on the Wi-Fi service sockets. Those options appear only on the loopback usbmux client sockets: `USBMuxConfigureNewClientSocket` (`sub_1d45e0`: send and receive buffers `0x10000`, keepalive on) and `USBMuxIntNewSocket` (`sub_1d4a80`: 127.0.0.1:27015, buffers `0x10400`). They matter for the USB path only. A function that sets TCP keepalive options (`sub_23f1c0`) belongs to the remote-pairing library, not to lockdown or AFC.
- TLS is statically linked LibreSSL 2.8.3. AFC calls `SSL_write` and `SSL_read` directly with up to the socket block size (1 MiB) per call.
- NOT FOUND: TLS record size control (assume the 16 KiB default) and anything on the Windows side that tunes the Wi-Fi radio.

### 7.7 Other reasons Apple's Wi-Fi sync does not stall (Q6)

CONFIRMED unless marked.

- Requests are large and rare: for a 5 to 30 MB track Apple does about 5 to 30 write round trips instead of 80 to 480 at 64 KiB. Open, close, rename and info checks are one round trip each.
- Metadata and data run on separate TCP and TLS sessions (section 7.4).
- Keep-awake is the power assertion and the heartbeat (section 6).
- Bulk application packages use a different channel, `SZConduit` (streaming zip), via `SZConduitSendPathWithPreflight` with a `PreferWifi` option, tried first in `AMDeviceSecureTransferPath` (MD RVA `0xf8250`; strings "Trying SZConduit for transfer", "PreferWifi", "falling back to AFC"). It is used for app installs only, not for Music assets. Delta transfer for apps uses `afc_stat` and `AFCKeyValueRead` per file ("Copying %s because afc_stat returned %d").
- AFC offers batch operations that Apple's host uses: `ReadDirectory` (packet 3) lists a whole directory in one packet; `GetSizeOfPathContents` (`0x21`) and `RemovePathAndContents` (`0x22`) work recursively on the phone in one request; `DirectoryEnumeratorRef*` (`0x23` to `0x26`) stream a listing; `ReadWithOffset` and `WriteWithOffset` (`0x27`, `0x28`) avoid a separate seek.
- NOT FOUND: any separate Windows service in the Wi-Fi data path, and any keep-alive traffic other than the assertion and the heartbeat.

### 7.8 AFC packet types seen in these binaries

| Type | Operation | Notes |
| --- | --- | --- |
| `0x03` | ReadDirectory | `AFCOperationCreateReadDirectory`, AMP `0x1405ad0b2` |
| `0x0a` | GetFileInfo | collision checks and the one post-copy stat |
| `0x0f` | FileRefRead | header `0x38` = `0x28` + fileref + length |
| `0x10` | FileRefWrite | header `0x30`, payload is the data |
| `0x19` | SetFSBlockSize | never called by Apple's code |
| `0x1a` | SetSocketBlockSize | never called by Apple's code |
| `0x1d` | GetFileHash | path only; returns a 20-byte digest (SHA-1) |
| `0x1f` | GetFileHashWithRange | prefix hash used by copy resume |
| `0x21` | GetSizeOfPathContents | recursive size |
| `0x22` | RemovePathAndContents | recursive delete |
| `0x23` to `0x26` | DirectoryEnumeratorRef* | streaming listing |
| `0x27`, `0x28` | ReadWithOffset, WriteWithOffset | no separate seek |

The AMP call sites of the builders (each has exactly one):

| Builder | AMP call site (RVA) | Function |
| --- | --- | --- |
| `AFCOperationCreateGetFileInfo` | `0x5a94f8`, `0x5aba91` | `sub_5a931c`, `sub_5ab6f0` |
| `AFCOperationCreateGetFileHash` | `0x5ac218` | `sub_5ac060` |
| `AFCOperationCreateGetFileHashWithRange` | `0x5ac5be` | `sub_5ac3f8` |
| `AFCOperationCreateOpenFile` | `0x5a8b89`, `0x5aa3e0` | `sub_5a88a4`, `sub_5aa204` |
| `AFCFileDescriptorCreateReadOperation` / `ReadAtPosition` | `0x5a7a61` / `0x5a78f8` | `sub_5a77b4` |
| `AFCFileDescriptorCreateWriteOperation` / `WriteAtPosition` | `0x5a7fd5` / `0x5a7e4a` | `sub_5a7c7c` |
| `AFCFileDescriptorCreateSetSizeOperation` | `0x5a73e8` | `sub_5a7370` |
| `AFCOperationCreateRenamePath` | `0x5ab0f3`, `0x5ab571` | `sub_5aae48`, `sub_5ab2c8` |
| `AFCOperationCreateRemovePath` / `RemovePathAndContents` | `0x5aa7b4` / `0x5acdeb` | `sub_5aa640` / `sub_5acc6c` |
| `AFCOperationCreateReadDirectory` | `0x5ad0b2` | `sub_5acf38` |
| `AFCOperationCreateGetSizeOfPathContents` | `0x5ac92d` | `sub_5ac798` |
| `AFCOperationCreateGetDeviceInfo` | `0x5adbea` | `sub_5adb54` |
| `AFCOperationCreateSetModTime` | `0x5aa004` | `sub_5a9e7c` |

### 7.9 The shared sync lock and sync notifications

CONFIRMED (static, AMPDevicesAgent 1.6.4.90). Apple's normal Music sync path takes the shared AFC sync lock before it starts the ATC session. The sync function (`0x56fc74` to `0x5712cc`) calls `SetIPodSyncInProgress(true)` (`0x49902c`) before `NotifyAirTrafficSyncStarted` (`0x46cfec`). On the false-to-true transition the setter runs the lock routine `0x498440`, which:

1. posts the notification `com.apple.itunes-mobdev.syncWillStart` (`0x498629`);
2. creates or resolves the root file `com.apple.itunes.lock_sync` and opens it (`0x498743`);
3. tries an AFC lock on it (`0x498791`, `AFCFileDescriptorCreateLockOperation` at `0x5a8191`); on contention it posts `syncLockRequest` (`0x4987f5`) and retries within a timeout;
4. on success posts `syncDidStart` (`0x498a53`) and creates the root flag file `com.apple.itunes.syncing`.

The finish routine (`0x498c4c`) removes the flag file, unlocks (`0x498e1e`, `UnlockOperation` at `0x5a824c`), closes the descriptor (`0x498e69`) and posts `syncDidFinish` (`0x498f51`). All four notification names carry the prefix `com.apple.itunes-mobdev.`; cancellation, suspend and resume names use `com.apple.itunes-client`. The same lock and notification sequence exists in libimobiledevice's `idevicebackup2` (nonblocking exclusive lock, up to 50 retries at 200 ms), which was previously the only public precedent.

CONFIRMED static (AMP2, 1.6.4.94). The same sequence is in the sync-start routine at `0x140498568` (log "perf> NotifyIPodSyncStarted() took %.2f ms"), with more detail than the reading above gave. It first retains the device, which wakes a phone that has gone (section 5.4), then runs in this order: post `syncWillStart` through the notification proxy; open `com.apple.itunes.lock_sync`; try the lock. While the lock is busy it posts `syncLockRequest` and tries again about every 0.1 s, for at most 10 s. On a timeout it closes the file and posts `com.apple.itunes-mobdev.syncFailedToStart`. On success it posts `syncDidStart` and creates `com.apple.itunes.syncing` if it is absent. It is called when a task first marks the device as changing (`0x1404b4f08`), from the sync task (`0x140571cb8`) and from the handlers at `0x1404a382c`, `0x140499154` and `0x140499b5c`, so it is not specific to a full sync. OPEN. The live order of lock and notifications was never captured from Apple's host, no recorded Linux session took this lock, what another Apple client does on `syncLockRequest` is that client's code, and the lock itself is enforced by the phone's `afcd`; neither was read. In the nine iOS 27.2 binaries read, none mentions `com.apple.itunes.lock_sync`, `com.apple.itunes.syncing` or the `com.apple.itunes-mobdev.` notifications. INFERRED: the Linux client does not take the lock (chapter 2, section 8.2 agrees). The phone accepted every recorded Linux session without it, so the lock appears to be a host-side courtesy toward other Apple clients and not a receiver requirement. A host that must coexist with Apple's own sync on the same phone should take the lock as Apple does, because the contention behaviour (`syncLockRequest`) was never tested.

## 8. Does Apple read back or hash files?

### 8.1 Verification after a copy (Q5 and Q3)

CONFIRMED. The sequence for a Music track is:

1. Copy through the engine of section 7.5. The writer checks the status of every write (call `sub_6aa994`, with a special case for -39 `eofErr` at `0x1406b1c8b`) and the close status.
2. Status triage: copy status codes are special-cased at `0x1402293d6` to `0x14022946f` (compared against -53, -36, -39, -43, -120, -206, -208; meanings not decoded). Failure goes to the log "copy> failed (%.3d) ...".
3. One AFC `GetFileInfo` of the written file (`sub_6aab9c` at `0x140229558`). The stat result is parsed by `sub_5a9008` (`st_size` at `0x1405a90e6`, `st_birthtime` `0x1405a91b3`, `st_mtime` `0x1405a9216`). `sub_361728` stores size and modification date in the host's track record (`cmp [rbx+0x68],rax` at `0x140361928`; date at `0x140361948`). The value is recorded, not compared with the source size. (That the stat result is the AFC stat and that the destination spec is `[rbp+0xf80]` is INFERRED from data flow.)
4. The recorded size is sent back to the phone in the next metadata operation as `location.file_size`. INFERRED: the phone may treat it as a consistency field.
5. Rename from the Airlock name to the bare AssetID.
6. `FileComplete` carries only `AssetID`, `Dataclass`, `AssetPath` (plus optional `Metadata`, `Anchor`). `FileProgress` carries `AssetProgress` and `OverallProgress`; `FileError` carries `ErrorCode` and `ErrorIsVisible`. No size, hash or timestamp is sent in any of them.
7. After `SyncFinished` the phone sends `AssetMetrics` (counts and physical sizes per asset type), which the host validates and logs. AMP's ATC path does no per-track catalogue read.

The summary: AFC write statuses, the close status, one `GetFileInfo`, the rename status, and the phone's own protocol replies. NOT FOUND: a check that size equals the source size, a hash, a read-back, a catalogue re-read. `JRCopyFiles` asserts `"context->options.replaceOption != kCopyFilesDoNotReplaceExistingItems"` (`0x1406b0ac9`): an existing destination is replaced, not skipped. A later `FileError` from the phone only reaches a handler that extracts the fields and logs them (`sub_460530`); there is no re-queue, delete or resend.

The AFC read operations in AMP have one call site each, in the generic read proc `sub_5a77b4`. The copy engine's reader reads only the source. INFERRED: no read-back follows the copy (static analysis cannot exclude one through indirect calls).

### 8.2 Hash entry points (Q1)

CONFIRMED unless marked.

Entry points in MD:

| Item | Detail |
| --- | --- |
| `AFCOperationCreateGetFileHash` | export, ordinal `0x60`, RVA `0x1175b0`. Nothing inside MD references it. |
| `AFCOperationCreateGetFileHashWithRange` | export, ordinal `0x61`, RVA `0x1176c0`. One call, at `0x1800ef3f8` inside `sub_ef170`. |
| Names | strings `GetFileHash` (`0x1802aac88`) and `GetFileHashWithRange` (`0x1802aaca8`) are entries of the AFC operation-name table `sub_17120`, next to `FileRefRead`, `FileRefWrite`, `GetFileInfo`, `RenamePath`, `SetModTime`, `GetSizeOfPathContents`. |
| `sub_ef170` | logs `"amd_get_filesize"`, `"ls: %lli; rs: %lli; lowest: %lli"`, `"running local SHA1(%s)"`, `"running remote SHA1(%s)"` under the logger name `"AMDeviceGetResumeAppendOffset"`. It computes a local SHA-1 of a prefix, asks the phone for the same range and compares. |
| Caller of `sub_ef170` | only `sub_f7280` (logger `"AMDeviceGetLocalOrRemoteOffsetToResume"`), which is not exported and has no reference anywhere in the image. In MD this resume helper is dead code (its purpose is INFERRED from names). |
| App transfer | `AMDeviceSecureTransferPath` (RVA `0xf8250`) uses stat, not hashes. `sub_f5250` ("delta_transfer_directory", "Need to copy %s") skips a file when the type bits, size and mtime all match (`0x1800f54ef` to `0x1800f554f`); after copying it sets the phone file's mtime to the local mtime with `AFCOperationCreateSetModTime` (`sub_f4530`, `0x1800f45bf`). The remote size is parsed with `atoi` (32-bit), which is fine for apps and not a pattern for large audio files. |
| CryptoAPI | MD imports `CryptCreateHash` and friends (17 wrappers at RVA `0x262c30` to `0x263cf0`); none of the music or app transfer paths touches them (INFERRED, not traced). |

Users in AMP and AT:

- AT imports no `AFC*` function and no hashing. Its only crypto imports are `CryptGenRandom`, `CryptAcquireContextA`, `CryptReleaseContext` (random numbers). AT2 is identical in this respect.
- AMP imports both hash operations (IAT `0x140824fd0` for `GetFileHash`, `0x140824fc8` for `GetFileHashWithRange`). Each has one call site: `0x1405ac218` (in `sub_5ac060`, messages `"AFC GetFileHash failed (0x%08X) ..."` and `"JRCFDataGetLength(hashData) == kAFCFileHashSize"`, 20 bytes at `0x1405ac329`) and `0x1405ac5be` (in `sub_5ac3f8`).
- AMP contains no CommonCrypto or BCrypt hash symbols. Any hashing (SHA-1 fallback, MD5 for Store downloads) is code inside the executable.
- The two functions are installed only as file-system procs. The AFC file-spec proc table (magic `'AFCP'` = `0x41464350`) is created lazily by `0x1405ae7e4` (table `0x140b9b220`); `sub_5ac060` is stored at table offset `+0x110` and `sub_5ac3f8` at `+0x118` (`0x1405ae9ba` to `0x1405ae9cf`).
- The only identified consumer is the copy-resume check `sub_6b134c` (RVA `0x6b134c`), called from the reader task at `0x1406b1747`. If source or destination is an AFC spec and the destination exists with length L smaller than the source, it hashes the first L bytes of both through slot `+0x118` (`0x1406b1517`, `0x1406b1551`) and compares 20 bytes (`0x1406b1573`); on equality the copy resumes at L (`cmove` at `0x1406b158c`). The fallback `sub_6ad818` hashes locally (assert `"dhHash.hashSize == kJRFileHashSize"`). It runs only when the copy option byte `[opts+0x10]` equals 3 (`0x1406b173a`). The option byte is built in `sub_2264dc` as `2 + (device kind == 'iPod' && [dev+0x2e02] & 0x20)`. What bit `0x20` means was not identified, so whether the Music path ever runs the resume hash is not proven (OPEN). It cannot run unless a shorter destination already exists.
- NOT FOUND: any consumer of slot `+0x110` (whole-file `GetFileHash`) anywhere in AMP. Indirect uses through other registers cannot be excluded.
- The same structure exists in AMP2: the two imports at IAT `0x140825fc8` and `0x140825fd0`, one call site each (`0x1405ac742`, `0x1405ac39c`), the resume check at `sub_6b14a8`, fallback `sub_6ad96c`. The hash and checksum string sets of AMP and AMP2 are identical.
- Store-style hashes such as `file-hash`, `package-file-hash`, `cover-image-hash`, `partial-md5`, `segment-md5` exist as keys or in download parsing. They arrive with item metadata or belong to Store downloads; INFERRED: none is computed from files on the phone.

Which paths hash on the phone:

| Path | Hash on phone? |
| --- | --- |
| Music sync through ATC (AMP) | No, apart from the possible partial-copy resume prefix hash gated by option 3 |
| App transfer through `AMDeviceSecureTransferPath` (MD) | No; type, size and mtime, then `SetModTime` |
| Resume helper in MD | SHA-1 of a prefix, but unreferenced |
| Backup, diagnostics and crash logs | Not examined |

### 8.3 How Apple knows a track is present

For transport purposes only: Apple does not look at the phone's audio files to decide what to send. It sends metadata operations keyed by persistent ID, and the phone answers with an `AssetManifest` listing the assets it still needs; the host copies exactly those (chapter 02). In a captured reset run the host staged 401 operations (1 `update_db_info`, 399 `insert_track`, 1 `insert_playlist`) and the phone asked for 54 assets.

## 9. The afcd GetFileHash leak

CONFIRMED (proven on the test iPhone over USB, phone just restarted, nothing else using AFC). Probe: a single AFC connection from the `idevice` library.

| Step | Result |
| --- | --- |
| 12,000 x open and close of `iTunes_Control/iTunes/iTunesPrefs` (1,232 bytes) | all succeed, 11.1 s |
| GetFileHash of the same file, with an open every 250 hashes | hash number 2,551 fails with `Afc(NoResources)` after 2.1 s |
| Open on the same connection, then on new connections 5 s and 35 s later | `Afc(NoResources)` |
| Open after 5 minutes with no connections | `Afc(NoResources)` |

- After the failure `GetFileInfo` and `GetDeviceInfo` still work. Every open and every GetFileHash fails. Nothing is logged by `afcd`. Only a phone restart clears it.
- `afcd` is one long-lived process (one PID across all connections; lockdownd hands each connection to it over XPC). Whatever each hash leaks accumulates across connections and runs and is not released when a connection closes or when the host waits.
- Plain opens do not leak, so the leak is in GetFileHash itself. INFERRED: most likely one file descriptor per request, with `afcd`'s limit near 2,560.
- The kernel logged "timed out stuck process ... [afcd], moving to idle band" during the first wedge, which came after two runs were cut short by phone sleeps. That wedge also lasted more than five minutes and was cleared only by a phone restart and one passcode unlock.
- It fits both observed wedges: the client hashed every track in each library capture, again in each verification and again after each sync batch. About 11,000 hashes had once been sent since the previous restart without a wedge, so a fresh `afcd` may replace an idle one that has not yet reached its limit (OPEN). It also fits earlier refused connections noted "soon after another connection hashed files".
- Consequence: a library above about 2,500 tracks would wedge the phone on its first full hash pass. Apple's own sync never asks for hashes (section 8). Do not send GetFileHash or GetFileHashWithRange in routine operation.

Controls after the replacement (one connection each): 12,000 stats, 6,000 open+read+close and 12,000 opens all succeeded and left `afcd` opening files. After all later runs it still opened files. `GetFileInfo`, `ReadDirectory` and `GetFileHashWithRange` were not probed specifically for leaks (OPEN for the last two; stat and open+read+close passed).

## 10. Measured transfer behaviour

All measurements are from the same phone and network. "Wi-Fi" means a locked phone kept awake as in section 6, on a link of about 200 Mbit/s. Ping RTT was about 84 ms on the unlocked phone's first requests after idle, about 22 ms on average when idle and about 3.5 ms back to back while traffic kept the radio awake.

### 10.1 Old and new transfer

Restore of a cleared library: 399 tracks, 8.2 GB, batches of 100.

| | 64 KiB requests, read-back of every upload | 1 MiB requests, phone-side hash |
| --- | --- | --- |
| Upload per track | 7.0 to 7.7 s | 1.74 s |
| One batch of 100 | 768 to 850 s | 276 s |
| Evidence files per batch (client-side logging) | about 130,000 (1.8 GB) | about 8,500 (156 MB) |

- Old: every 64 KiB request was one lock-step round trip (about 10 ms on Wi-Fi under load) and every upload was read back in full, so each track crossed the link twice.
- New: a steady 1 MiB write takes about 40 ms, about 26 MB/s, which is the link speed. Small requests take 3 to 6 ms while traffic keeps the radio awake. The first write on a new connection takes about 250 ms (TCP slow start). The phone's GetFileHash of a 24 MB file took 33 ms. A second AFC connection would not help, because writes already fill the link.
- What remains per batch of 100: about 40 s before the uploads (state capture, metadata, sync session) and 45 to 65 s after (catalogue and index capture, cover checks).
- One 64 KiB write in 199,167 got no reply for 10 s (the old per-request limit); one other took 8.9 s and nine took over 1 s. These are Wi-Fi retransmissions on a healthy connection. A batch cut short by this was undone cleanly. Requests were given 30 s afterwards.
- This answers an earlier open question: the phone accepts 1 MiB AFC writes and reads over Wi-Fi.

### 10.2 After removing phone hashing

Uploads are checked by their write, size, close and rename replies and by a stat of the stored size. A fingerprint cache on the host is keyed by device, path, size, birth time and modification time; an upload stores its source's fingerprint, so the capture after a batch reads no audio back. CONFIRMED: the phone's move from the staging folder to `iTunes_Control/Music` keeps both the birth time and the modification time. Every capture after the restore's four batches and after two single inserts found each new file under the stat its upload had recorded.

Timings for 399 tracks (8.2 GB) and 398 covers, phone plugged in:

| Operation | Hash-based build | Without phone hashing |
| --- | --- | --- |
| Library capture, USB | 13 s | 1.0 s |
| Library capture, Wi-Fi | 27 s | 13.4 to 14.9 s |
| Full verification, USB | 36 s | 15.1 to 17.7 s |
| Full verification, Wi-Fi | 97 s | 64.3 to 66.2 s |
| Clear library, USB | (Wi-Fi: 194 s) | 61.8 s |
| Restore, USB, 398 tracks | 2.1 to 2.4 s per track (earlier build) | 482 s |
| Delete over Wi-Fi | 94 s (one track) | 50 s (three tracks) |
| Mixed sync over Wi-Fi (MP3 batch, two single inserts, covers) | 80 s (one track and cover) | 126.5 s |

- The first capture with an empty fingerprint cache copies everything once: 223 s over USB. A forced full read-back of all audio over USB takes 221 to 225 s; after the restore it read back all 399 uploaded files and every byte matched.
- Restore: each batch of 100 took 65 to 73 s from plan to last upload, and about 10 s more to capture and verify it. 2 min 46 s went to reading and hashing the 399 local sources and planning before the first batch.
- A Wi-Fi verification spends about 20 s capturing state and about 41 s on cover checks (reading 398 originals and renditions).
- Cover decode checks: one external process per group of up to 64 renditions (instead of one per cover, about 0.2 s each) gave identical hashes for all 394 decoded renditions (chapter 06, cover art).
- A full read-back never needed more than four operations beyond one per MiB for a file.

### 10.3 Pipelined stats and the speed pass

CONFIRMED on the phone over Wi-Fi, with 403 tracks (8.2 GB) and 402 covers.

- **`afcd` answers pipelined stats.** A client sent up to 64 `GetFileInfo` requests on one connection before reading any reply. `afcd` answered them in order, and each reply carried its request's packet number, which the client checked. Every index pass, verification and capture runs this way, and none has faulted. Only stats were pipelined: reads, writes and opens stayed one at a time.
- **Fewer connections for uploads.** The phone tolerates a bounded number of operations per AFC connection, so an insert batch's uploads are spread over as few connections as that allowance fits for its 1 MiB writes, instead of one per file.
- **Fewer reads.** A cover whose original and rendition keep their stats is not read again (its earlier proof is reused); a capture that copied nothing is not stat again at its end; a batch reuses the run's last complete capture when the catalogue is unchanged. These are client-side choices; chapter 07 gives them.

| Operation over Wi-Fi | Before the speed pass | After the speed pass |
| --- | ---: | ---: |
| Library dry run (capture and compare 399 sources) | 142 s | 17.6 s |
| Full verification (403 audio files, 402 covers) | 66.5 s | 17.3 s (53.1 s without reusable cover proofs) |
| Insert batch of 12 short tones (10 ALAC with covers, 2 MP3) | 62.8 s | 28.2 s |
| Delete of those 12 tones | 44.1 s | 21.8 s |
| Delete of 399 tracks (4 sessions) | | 58.9 s |
| Restore of 398 tracks with covers in 4 batches of 100 | | 539.7 s |

The restore over Wi-Fi took 539.7 s against 482 s over USB (section 10.2). A dry run whose capture had to copy every file of the phone over Wi-Fi took 9 min 57 s for 8.2 GB, so the copy ran at about 14 MB/s or faster; the next dry run, served from the host cache, took 18.5 s. A command started while the phone was still waking took 72 s to find it, the next 8.4 s. Left as they are: the two catalogue reads that guard each capture (about 0.45 s per 7 MB read over Wi-Fi), the 6 s sleep watch, and writes, which stay one at a time.

## 11. Notes for implementers

Advice the evidence above supports:

1. Use 1 MiB for AFC reads and writes. Send header and payload in one TLS write where possible; Apple's client coalesces only up to 8 KiB and sends larger packets as two writes.
2. Keep one write or read in flight per connection, as Apple does. A second connection for file data is what Apple does over Wi-Fi; on the 200 Mbit/s link tested here it did not help, because 1 MiB writes already saturate it. Stats may be pipelined (up to 64 were tested): `afcd` answers them in order, and each reply's packet number should be checked against its request (section 10.3).
3. Do not write a file and then read it back or hash it on the happy path. Rely on per-write status, the close status, a stat of the stored size and the phone's own completion messages. Keep any full read-back for audits, and run it with the host-side cache of stats. A complete audio pass over USB read 8.83 GB for 434 tracks. The whole run, with the cover checks, took about 6 minutes.
4. Never send GetFileHash or GetFileHashWithRange in routine operation (section 9). Resume by re-sending, or by reading the existing prefix with ordinary reads and comparing on the host.
5. For Wi-Fi: keep the MAC from the phone's Bonjour instance name and its last address; wake it with Apple's multicast magic packet for that MAC (224.0.0.251:9) while browsing, and with a unicast UDP datagram to port 9 before each connection; keep a heartbeat connection open; take the `AMDPowerAssertionTypeWirelessSync` assertion (60 s timeout, renew every 20 s on a new connection each time); watch the heartbeat for `SleepyTime` for 6 s after taking the phone; and let only one process per host use the phone.
6. Set `TCP_NODELAY`, use non-blocking I/O with a 60 s operation timeout and 25 s send and receive timeouts on lockdown and service sockets, as Apple does. Apple sets no socket buffer sizes or keepalive on the Wi-Fi sockets. Allow 30 s per AFC request on Wi-Fi: occasional retransmission stalls of 9 to 10 s occur on healthy links.
7. Accept that `Airlock` folders can be absent (after a restart) and create them before the first upload. Expect a killed upload to leave its partial file in `Airlock/Media`; the phone neither claims nor cleans it (chapter 05). Close every opened AFC handle explicitly, including after errors. Discard ATC connections after any error or cancellation.
8. Use `ReadDirectory` and `GetSizeOfPathContents` for listings and sizes, and `RemovePathAndContents` for trees, instead of one stat per file.
9. To find a sleeping phone on Wi-Fi, wake it by the MAC in its Bonjour name and take its address from the Bonjour answer that follows, as Apple's hosts do (sections 5.4 and 5.9). On Linux this needs no privilege: an ordinary UDP socket, with the interface chosen by `IP_MULTICAST_IF` and a TTL of 1. Apple's Windows code leaves both to the system; on Linux that can send the packet out through a VPN that holds the default route. Other approaches and why they fall short:
   - A sweep of the subnet, one datagram per address while watching the neighbour table, needs no privilege, but the sleeping phone answers ARP late or not at all (section 5.3).
   - The IPv6 address in the instance name is made from the MAC, not taken from the interface, and got no neighbour answer (section 5.2).
   - A Bonjour Sleep Proxy does nothing for an iPhone (section 5.3).
   - Apple's macOS wake, a raw frame of ethertype `0x0842` to the MAC, needs `CAP_NET_RAW` and is untried (section 5.4).
   - A static neighbour entry for the last address needs `CAP_NET_ADMIN`, and still the address.

## 12. Open questions

| # | Question | Status |
| --- | --- | --- |
| 1 | Does an ATC `PowerAssertion {Enabled: true}` alone keep a locked Wi-Fi phone awake for a whole sync? | OPEN. The `assertion_agent` route works (section 6.3). The phone's code read has no handler for that message name. An open ATC socket takes its own assertion; its kind is unread. |
| 2 | Does a locked phone on its charger stay awake on Wi-Fi without any assertion? Apple's automatic Wi-Fi sync runs only while charging. | OPEN. Section 5.8 gives the phone's part of the automatic sync: it wakes a known host when it starts charging on Wi-Fi. |
| 3 | Does `afcd` tolerate more than one outstanding request on one connection? Apple never tries. | Answered for stats: 64 `GetFileInfo` requests in flight were answered in order (section 10.3). Reads and writes untested. |
| 4 | Does a third AFC connection help, or does `afcd` throttle? Apple never uses more than two. | OPEN. A second did not help on a 200 Mbit/s link. |
| 5 | Do `GetFileInfo`, `ReadDirectory`, `FileRefRead` or `GetFileHashWithRange` leak in `afcd` like `GetFileHash`? | Partly answered: 12,000 stats and 6,000 open+read+close did not leak. `ReadDirectory` and ranged hash untested. |
| 6 | What is the root cause of usbmuxd not re-publishing the phone after a virtual-machine handoff? | OPEN |
| 7 | What made an instrumented Windows host exit 0.8 s after a USB attach, when an uninstrumented one survived? | OPEN |
| 8 | What bit `0x20` of `[dev+0x2e02]` means, and whether the Music path ever runs Apple's resume hash. | OPEN. In AMP2 the bit is copied from a byte of the device record (`0x140276798`); where that byte comes from was not followed. |
| 9 | Does a fresh `afcd` replace a wedged or idle one before the limit is reached? | OPEN |
| 10 | The artwork copy path of AMP (callers of `CopyGenericFile` and `CopyPromisedData`) and the Windows read chunk size. | NOT FOUND |
| 11 | TLS record size on Apple's AFC connections. | NOT FOUND (assume 16 KiB) |
| 12 | Does a Music sync need the `com.apple.itunes.lock_sync` lock, and what happens when Apple's host and a second host contend for it? | OPEN. No recorded Linux session took the lock. Apple's order of notifications and retries is read (section 7.9); the phone's `afcd` and other clients are not. |
| 13 | How often does a phone rotate its private Wi-Fi address on a home network? After each rotation the multicast wake fails until a host sees the phone awake once (section 5.4). | OPEN |
| 14 | Does the phone need `NightNight` in answer to `SleepyTime`? Apple's host sends it; `rustunes` does not (section 5.9). | OPEN |
| 15 | Do Apple's three overlapping bursts wake a deeply asleep phone more reliably than one? A single burst woke it in every multicast trial (section 5.4). | OPEN |
| 16 | Does a magic packet for the hardware MAC earn `lockdownd`'s 30 s `wake-on-wlan` assertion, and why do unicast UDP 7 and 9 wake the phone whatever they carry? Both depend on the Wi-Fi firmware and wifid, which were not read (section 5.4). | OPEN |
| 17 | Does Apple's macOS wake, a raw frame of ethertype `0x0842` to the MAC, wake the phone? | OPEN. Untried: it needs a raw socket (section 5.4). |
| 18 | Which part of iTunes used the wake API? | OPEN (section 5.4). What calls the agent's device-lock routine that wakes a phone is answered for Apple Devices 1.1540.24088.0. |
| 19 | Does a host that wants Apple's automatic Wi-Fi sync need the lockdown keys of section 5.8 (`WiFiSyncingUserIDs`, `WiFiSyncingLibraries`, `WirelessBuddyID`), and does the phone's connection to the host need a listener? | OPEN. No reader of the keys in the nine iOS 27.2 binaries read (section 5.8). |
| 20 | Does the phone's wake of a host (section 5.8) fire when `atc` starts while the phone is already charging on Wi-Fi? | OPEN. The observer is registered at the end of `atc` start-up; the monitor's behaviour at registration was not lifted. |

## 13. Evidence

Phone: iPhone17,2, iOS 27.0.1, build 24A446.

### 13.1 Linux sessions against the phone

- Host and phone inventory; pairing record inspection; passive ATC start over USB (the four startup messages).
- usbmuxd discovery failures after virtual-machine handoffs and the cable reconnect that fixed them; reuse of AFC primitives; ATC connection reuse after errors; first Ping and Pong.
- Complete audio pass of 434 tracks (8.83 GB) over USB; AFC status 8 on a deleted track's file.
- First Wi-Fi sessions: direct TCP to lockdown, services with TLS, Bonjour and authTag, wake datagram table, `assertion_agent` and ATC refusals without a heartbeat, locked-phone keep-awake runs (3 minutes and 287 s), the first `afcd` wedge.
- `afcd` probe: 12,000 opens, then GetFileHash until failure at request 2,551; controls of 12,000 stats, 6,000 open-read-close and 12,000 opens.
- Restore of a 399-track library (8.2 GB) in batches of 100 with 64 KiB requests and read-back, then with 1 MiB requests; removal of phone hashing; timing tables of section 10.
- Timings before and after pipelined stats and the other speed changes; a deferred sleep watch tried and reverted; a Wi-Fi restore of 398 tracks (section 10.3).
- A dry run whose capture copied every file over Wi-Fi, then one served from the host cache.
- A locked phone woken with no address known, by Apple's multicast magic packet for the MAC in its Bonjour name, and left asleep by the same burst for the pairing record's hardware MAC and for a made-up MAC (section 5.4).
- A sleeping phone missed by an ARP sweep of the subnet, and a datagram to the IPv6 address in its Bonjour name that got no neighbour answer (sections 5.3 and 5.4).

### 13.2 Windows host

Apple Devices 1.1540.23042.0 ran in a Windows virtual machine.

- A run with a dynamic-instrumentation observer attached ended about 0.8 s after the USB attach. A fresh uninstrumented host then survived a 120 s phone connection with no manual sync (section 4.3).
- No traffic of Apple's host was captured below the application level. The AFC chunk sizes, connection counts and hash use of Apple's host in sections 7 and 8 come from static analysis, not from a network trace.

### 13.3 Static analysis of Apple's binaries

Disassembly (objdump), string extraction and a small PE parser, with no code executed. The packages and binaries are those of section 1:

| Binary | Version | SHA-256 |
| --- | --- | --- |
| MobileDevice.dll | 1827.100.17.2 (Apple Devices 1.1540.23042.0) | `de08e3324f24dbcbc0597b78f797670f18f53faa58819cda3c32fa3cebcb9d39` |
| AMPDevicesAgent.exe | 1.6.4.90 (1.1540.23042.0) | `ad957f32107b7177969b3cb11b91e3922d27e622b53f9240b65cb457522111f9` |
| AirTrafficHost.dll | 4025.400.1.5 (1.1540.23042.0) | `0d38b01c21d57a9f3ca32c15d4b2b8aa0557d43a724b4745f1fb122322f4eecd` |
| AMPDevicesAgent.exe | 1.6.4.94 (1.1540.24088.0) | `f5e0f2115283e8719df383baf59d9b8a6f5a2ec39e566fbe802357f2d11e6fa9` |
| AirTrafficHost.dll | 4026.110.1.6 (1.1540.24088.0) | `230445f73c4887ff46adfb7a9a25ed83fb99b6abc9bc341fcb8349bad3a7664b` |
| MobileDevice.dll | 1860.2.5.1 (1.1540.24088.0) | `929e4c3582eede3cde35eabb31ad8211defcd425448fd75b5353073d6bd46812` |
| mDNSResponderDLL.dll | 3.1.0.2, mDNSResponder-2096 (1.1540.24088.0) | `7895b46840a39bc05d04748dc609f0803e6859b1a18b9d33bf522ca323df74f8` |
| AppleMobileDeviceProcess_main.dll | mux 571.0.0.0.1 (1.1540.24088.0) | `5022ca3e850cde5f7bce9246bfb0a658f324cdad589f6809d6d2fffc66d3b157` |
| AppleMobileDeviceService_main.dll | mux 571.0.0.0.1 (Apple Mobile Device Support 1860.49.2.1) | `9f5f53da4a0f664f2d48281eb0953b8a52d1e99db35ccfb644162fec8009556c` |
| MobileDevice64.dll | 1860.49.2.1 (Apple Mobile Device Support 1860.49.2.1) | `2f2504bbfe577e296ca2fd8c4661805a04bf0da200fcb7f85b18d2674b48ef60` |

Findings about AMP in sections 7 and 8 were read in 1.6.4.90. The hash and checksum string sets of 1.6.4.94 match, and the two hash call sites exist there too. Its copy and connection code was not re-read. The host's side of section 5.8, the Wi-Fi connect of section 5.1, the browse of section 5.2, the wake of section 5.4 and the mux of section 5.9 were read in the 1.1540.24088.0 binaries. The binaries of Apple Mobile Device Support 1860.49.2.1, from iTunes 12.13 for Windows, were compared with them function by function after masking addresses.

Sections 3.2 and 5.8, and the static paragraphs of sections 5.1 to 5.4 and 6.2, also rest on the firmware of iOS 27.2 (24B119): `usr/libexec/lockdownd` from the system volume (SHA-256 `1aee64771b85cb3c5be083c3862f9039dd0c0149f9ed224209176531d20b4b22`) and the AirTrafficDevice framework from the dyld shared cache, read as described in chapter 09, section 13.1. Nothing in sections 3.2 and 5.8 was observed on a phone.

The newer host package (1.1540.24088.0: AMPDevicesAgent, AirTrafficHost, MobileDevice, mDNSResponderDLL) and the iOS 27.2 binaries were later read again in decompiled C. That re-reading settled the claims of sections 3.2 (the ManagedConfiguration lookup), 5.1 (the passcode path), 5.4 (the spacing of Apple's wake queries and the caller of the device lock), 5.8 (the phone's conditions, the port of its connection and the host's listener), 5.9 (the reconfirm), 7.2 and 7.3 (the AFC defaults and the in-flight limit in the newer MobileDevice) and 7.9 (the order of the sync lock). Static reading is not device acceptance; none of it was exercised on a phone. `afcd`, `heartbeatd`, `wifid`, the phone's Bonjour daemon and the iTunes 12.13 binaries were not part of that reading.

### 13.4 Open-source code

The Rust `idevice` crate 0.1.68 (AFC client, mDNS browsing, `AfcClient` used for the `afcd` probe) and the libimobiledevice `idevicebackup2` sync lock were read for comparison (sections 4.4, 5.2 and 7.9).

Apple's open-source mDNSResponder (tags mDNSResponder-2200.0.8 and mDNSResponder-2600.140.3, the last that still has the macOS platform code, and a 2881.0.25 tree) and XNU (tag xnu-12377.121.6) were read to interpret the binaries in sections 5.3, 5.4 and 5.9. The Windows wake was checked against MDNS itself. Statements that rest on the source alone, such as the phone's Bonjour behaviour and the macOS wake, are marked INFERRED or name the source file.

### 13.5 Measurements

Transfer, library capture, verification, clear and restore timings (section 10) were measured on one phone and one 200 Mbit/s network. Idle ping RTT was about 22 ms, about 84 ms on the first requests after idle, and about 3.5 ms while traffic kept the radio awake.

### 13.6 Strength of the evidence

The Wi-Fi findings (sections 5, 6, 9, 10), including the pipelined stats of section 10.3, were observed on the phone. The AFC, assertion and socket details of Apple's host (sections 6.1, 7, 8) were read from code and not seen on a network. So were the browse, wake and heartbeat of Apple's hosts and the phone's own advertisement and sleep handling (sections 5.2 to 5.4 and 5.9); of these, only the wake table and the observations in section 5.3 were seen on the phone. Items marked INFERRED, NOT FOUND or OPEN were not observed.
