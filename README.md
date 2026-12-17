# Freeport

A VPN for Cloudflare WARP, built for networks that block it: an Android app
(`app/`) and a Linux command-line tool (`desktop/`). One transport — MASQUE
H2 — one public SOCKS5 port, no interface to click through, with region
unlock: a second exit, outside Cloudflare, for the services that refuse
where the tunnel lands.

## The Linux CLI

One binary, one command. It connects through Cloudflare WARP over MASQUE H2
(HTTP/2 on TCP 443, the most reliable path on networks that block WARP) and
serves a SOCKS5 proxy while it runs:

```bash
./freeport
```

- **Public by default**: the proxy listens on `0.0.0.0:1819`, so other
  machines on the network — not only this one — can point at it. `--bind
  127.0.0.1` keeps it local; `--port` moves it.
- **Region unlock is on by default**: once the tunnel carries, a Psiphon
  relay comes up behind it (its own SOCKS port, dialled *through* the
  tunnel) and the front port hands traffic to it, so the exit is one of
  Psiphon's own servers abroad instead of Cloudflare's view of this line.
  `--exit-country DE` picks the country; empty lets Psiphon pick. If
  Psiphon lands somewhere services refuse, it moves itself to Germany. A
  relay that is down holds traffic rather than letting it leave from the
  refused exit — and a relay that will not come up never takes the tunnel
  with it. `--no-unlock-region` stays on the tunnel's own exit.
- **The port opens itself**: on start, ufw or firewalld gets an allow rule
  for the port when either is present and the rights allow it; otherwise the
  log prints the command to run by hand. `--no-firewall` skips this.
- **IPv4 only**: the tunnel, the edge scan and the listener all speak IPv4.
- **SOCKS only**: no TUN interface, no system proxy, no HTTP proxy — clients
  talk SOCKS5 to port 1819, everything else is left to the OS.
- **No window**: logs to stdout, stops cleanly on Ctrl-C or SIGTERM.

Point anything that speaks SOCKS5 at `socks5://<this machine>:1819` — a
browser's proxy field, `curl --socks5 <host>:1819 https://example.com`, or
the Happ app on a phone — and its traffic rides the tunnel.

The reconnect loop never gives up on its own: drops usually come from a
network change and fix themselves, so it retries with a backoff until told
to stop.

### Install

Grab `freeport-<version>-linux-x64` from a
[release](https://github.com/kiantaei/freeport-linux/releases), mark it
executable and run it. It is built on ubuntu-22.04, so it needs a glibc of
2.35 or newer — Ubuntu 22.04, Debian 12 and anything after that. There is no
other packaging: one file, one command.

### Building

Needs Rust (1.75+), Go, CMake and libclang (BoringSSL's build and bindgen
want them):

```bash
sudo apt install golang-go cmake libclang-dev
desktop/scripts/fetch-core.sh
desktop/scripts/build-psiphon.sh amd64
cd desktop && cargo build --release -p freeport-cli
```

The core comes from Aether 2.5.0, fetched and patched by `fetch-core.sh`.
`build-psiphon.sh` builds Psiphon's console client (Go 1.26+) into
`desktop/engine/assets/`, where `build.rs` embeds it for region unlock.
The binary lands in `desktop/target/release/freeport`. Releases are built by
GitHub Actions when a `desktop-*` release is published.

### What was removed in 1.5.0

The desktop app used to be a Tauri window with Auto, MASQUE, MASQUE H3,
WireGuard, Warp in Warp, V2Ray, Psiphon and Tor transports, TUN mode, system
proxy, per-app routing and Wi-Fi sharing. 1.5.0 keeps only MASQUE H2 and the
SOCKS front: the GUI, the other transports, TUN, the system-proxy bridges and
the embedded Arti, Snowflake, sing-box and Xray helpers are gone from the
code and the binary. With Cloudflare unreachable on MASQUE H2 there is no
fallback transport — the CLI keeps retrying. 1.6.0 brings the embedded
Psiphon back for one job: region unlock behind the MASQUE H2 tunnel, the
same option Desktop 1.4.0 and Android 3.4.0 ship.

## The Android app

The phone app keeps everything the desktop used to have: the four WARP
transports, Psiphon, Tor, public V2Ray configs, per-app routing and the
interface in English, Persian, Kurdish (Sorani), Kurdish (Kurmanji) and
Simplified Chinese.

| Screen | |
|---|---|
| **Connect** | One button that fills as the connection is made — the scan's real progress while it looks for a route, then a closed green ring once traffic is flowing. The four transports below it. |
| **Settings** | Routing (whole device or chosen apps) · scan mode, obfuscation, IP family · language · advanced core flags, folded away · about |
| **Log** | The app's own steps and the core's, in the order they happened |

If a transport stops getting through, the app moves to another on its own
after a couple of failed attempts, and returns to the chosen one once a
connection holds. The order is deliberate: when MASQUE over QUIC is being
dropped, the next thing tried is WireGuard rather than the other MASQUE.

| Card | Core transport |
|---|---|
| Warp in Warp | nested wireguard |
| MASQUE | `masque` |
| MASQUE H2 | `masque` over HTTP/2 |
| WireGuard | `wg` |

Every connection scans afresh. The core's `*-lastconn.toml` is removed before
each attempt and `--no-quick-reconnect` is passed: reusing the last gateway
made the first connection instant but pinned the session to whichever edge
answered first, which was regularly a slow one.

## How traffic actually moves

Warp exposes a SOCKS5 proxy; it does not read IP packets. The app adds the
missing half:

1. `VpnService` raises a TUN interface and excludes the app's own uid, so the
   core's sockets reach the edge directly instead of looping into the tunnel.
2. [hev-socks5-tunnel](https://github.com/heiher/hev-socks5-tunnel) reads raw
   packets off that interface and replays each flow as a SOCKS5 connection.
   UDP rides SOCKS5 UDP ASSOCIATE, which the core implements — without it DNS
   inside the tunnel would have nowhere to go.
3. The tunnel is only declared up once the core's proxy is actually
   listening. Starting tun2socks against a listener that is not up yet gives
   a tunnel that reports success and carries nothing.

Each session takes the first free local port from 1819 upward, because a
cancelled core job does not always release the one it had.

## Building the Android app

Needs Android Studio (or the command line tools) with a JDK 17 or 21.

```bash
./gradlew assembleRelease
```

This produces three apks in `app/build/outputs/apk/release/`: one for
`arm64-v8a` (almost every phone from the last several years), one for
`armeabi-v7a` (older and budget 32-bit phones) and a universal one that
carries every ABI. They share a version code, so any can replace any other.

Without `libwarp.so` the app runs on a simulated core: the interface works,
nothing is tunnelled, and the connect screen says so.

For the real thing:

```bash
ANDROID_NDK_HOME=~/Library/Android/sdk/ndk/26.1.10909125 scripts/build-core.sh
./gradlew assembleRelease
```

That script builds BoringSSL against the NDK toolchain, then the core, the
JNI shim and tun2socks, for arm64-v8a, armeabi-v7a and x86_64, and drops them
all into `app/src/main/jniLibs/`. Set `ABIS` to narrow it down.

Release builds are signed with the key named in `keystore.properties`, which
is not in version control. Create your own:

```bash
keytool -genkeypair -v -keystore release.jks -alias freeport \
  -keyalg RSA -keysize 2048 -validity 10000
```

```properties
storeFile=release.jks
storePassword=…
keyAlias=freeport
keyPassword=…
```

## Layout

```
desktop/                  the Linux CLI
├── cli/src/main.rs       the command: flags, logging, firewall, signals
├── engine/               route discovery, the MASQUE H2 tunnel, the SOCKS front
└── scripts/fetch-core.sh puts the core sources next to this repository

app/src/main/
├── cpp/warp_jni.c          JNI shim over the core's C API, plus its log pipe
├── jniLibs/                  the three native libraries (built, not in git)
└── java/io/github/mhammaddawudi/freeport/
    ├── core/                 the seam to the core: job API as suspend calls,
    │                         a simulated implementation, the session engine
    ├── data/                 settings and the enums that mirror the core's
    │                         own wire strings
    ├── vpn/                  VpnService, per-app routing, tun2socks bridge
    └── ui/                   theme, drawn icon set, screens
```

## Licence

The Warp core is AGPL-3.0, and this app links it, so the combined work is AGPL-3.0
as well: anyone you give a build to is entitled to its source. See NOTICE.md
for the other components.
