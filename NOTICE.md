# Third-party components

## Warp core — AGPL-3.0
Based on Aether by CluvexStudio: https://github.com/CluvexStudio/Aether

The circumvention core, fetched by `desktop/scripts/fetch-core.sh` (which
renames it, `scripts/rebrand-core.sh`, and applies Freeport's changes,
`scripts/core-patches/`) and linked into the Linux CLI as a Rust crate. Because
the CLI links it, the whole work is covered by the AGPL-3.0: if you distribute
a build, you have to offer its source to whoever receives it. The Android app
links the same core as `libwarp.so`, built by `scripts/build-core.sh`.

## hev-socks5-tunnel — MIT
https://github.com/heiher/hev-socks5-tunnel
Copyright (c) 2022 hev

Turns the Android app's TUN interface into SOCKS5 connections
(`libhev-socks5-tunnel.so`).

## BoringSSL — ISC / OpenSSL licence
https://boringssl.googlesource.com/boringssl

Statically linked into the core through the `boring` crate.

## GitHub mark
The GitHub logo in `app/src/main/res/drawable/ic_github.xml` is a trademark
of GitHub, Inc., used only to link to a profile.
