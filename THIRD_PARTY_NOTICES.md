# Third-party notices

This inventory accompanies the Volna Linux x86-64 build. It covers the locked Cargo build graph for `x86_64-unknown-linux-gnu` (`cargo tree -e normal,build` with the release defaults), including build-only dependencies and procedural macros. It does not claim that every listed package is linked into the executable.

The application remains under its own rights; no license for Volna itself is granted by this file. In the Linux archive mpv, the terminal, Python/Gio, curl and PulseAudio/PipeWire command-line tools are separately installed runtime programs and are not included. The Windows and macOS parity archives additionally bundle runtime programs; see [Bundled programs](#bundled-programs-windows--macos-parity-archives) below. Platform-specific Rust crates (for example the `windows` crate on Windows builds) are covered by the same permissive terms as the rest of the graph and are not listed per-platform in the table above.

[Standard library notices](third_party_licenses/rust-standard-library/COPYRIGHT-library.html) and [accompanying license texts](third_party_licenses/rust-standard-library/) are from the Linux Rust 1.100.1 distribution used for this binary.

Original notices were copied byte-for-byte from cached crate distributions. For the three Lofty workspace packages whose crate archive does not include its declared license files, the workspace-root texts come from each published crate's exact source revision (linked in the table). Identical files are shared; the filename prefix records the first twelve hex digits of the content's SHA-256 digest. The license expressions below are those declared by upstream.

| Crate | Version | Upstream license expression | Original text(s) |
| --- | --- | --- | --- |
| [adler2](https://crates.io/crates/adler2/2.0.1) | 2.0.1 | 0BSD OR MIT OR Apache-2.0 | [LICENSE-0BSD](third_party_licenses/861399f8c21c-LICENSE-0BSD) · [LICENSE-APACHE](third_party_licenses/8ada45cd9f84-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [allocator-api2](https://crates.io/crates/allocator-api2/0.2.22) | 0.2.22 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/20fe7b00e904-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/36516aefdc84-LICENSE-MIT) |
| [anyhow](https://crates.io/crates/anyhow/1.0.105) | 1.0.105 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [autocfg](https://crates.io/crates/autocfg/1.5.2) | 1.5.2 | Apache-2.0 OR MIT | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/27995d58ad5c-LICENSE-MIT) |
| [bitflags](https://crates.io/crates/bitflags/2.13.2) | 2.13.2 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6485b8ed310d-LICENSE-MIT) |
| [bytemuck](https://crates.io/crates/bytemuck/1.25.2) | 1.25.2 | Zlib OR Apache-2.0 OR MIT | [LICENSE-APACHE](third_party_licenses/e3ba223bb142-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/9df9ba60a11a-LICENSE-MIT) · [LICENSE-ZLIB](third_party_licenses/84b34dd7608f-LICENSE-ZLIB) |
| [byteorder](https://crates.io/crates/byteorder/1.5.1) | 1.5.1 | Unlicense OR MIT | [COPYING](third_party_licenses/01c266bced4a-COPYING) · [LICENSE-MIT](third_party_licenses/0f96a83840e1-LICENSE-MIT) · [UNLICENSE](third_party_licenses/7e12e5df4bae-UNLICENSE) |
| [byteorder-lite](https://crates.io/crates/byteorder-lite/0.1.0) | 0.1.0 | Unlicense OR MIT | [LICENSE-MIT](third_party_licenses/0f96a83840e1-LICENSE-MIT) · [UNLICENSE](third_party_licenses/7e12e5df4bae-UNLICENSE) |
| [castaway](https://crates.io/crates/castaway/0.2.4) | 0.2.4 | MIT | [LICENSE](third_party_licenses/f98e09091d5a-LICENSE) |
| [cfg-if](https://crates.io/crates/cfg-if/1.0.5) | 1.0.5 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/378f5840b258-LICENSE-MIT) |
| [compact_str](https://crates.io/crates/compact_str/0.9.1) | 0.9.1 | MIT | [LICENSE](third_party_licenses/0d52feec7958-LICENSE) |
| [convert_case](https://crates.io/crates/convert_case/0.10.0) | 0.10.0 | MIT | [LICENSE](third_party_licenses/aed7b1758e35-LICENSE) |
| [crc32fast](https://crates.io/crates/crc32fast/1.5.6) | 1.5.6 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/c6596eb7be85-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/61d383b05b87-LICENSE-MIT) |
| [critical-section](https://crates.io/crates/critical-section/1.2.0) | 1.2.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/fee6bdac4b91-LICENSE-MIT) |
| [crossterm](https://crates.io/crates/crossterm/0.29.0) | 0.29.0 | MIT | [LICENSE](third_party_licenses/aca4760f2a5e-LICENSE) |
| [darling](https://crates.io/crates/darling/0.24.1) | 0.24.1 | MIT | [LICENSE](third_party_licenses/8ea93490d74a-LICENSE) |
| [darling_core](https://crates.io/crates/darling_core/0.24.1) | 0.24.1 | MIT | [LICENSE](third_party_licenses/8ea93490d74a-LICENSE) |
| [darling_macro](https://crates.io/crates/darling_macro/0.24.1) | 0.24.1 | MIT | [LICENSE](third_party_licenses/8ea93490d74a-LICENSE) |
| [data-encoding](https://crates.io/crates/data-encoding/2.11.1) | 2.11.1 | MIT | [LICENSE](third_party_licenses/b68ad1a3367b-LICENSE) |
| [deranged](https://crates.io/crates/deranged/0.5.9) | 0.5.9 | MIT OR Apache-2.0 | [LICENSE-Apache](third_party_licenses/edd65bdd8895-LICENSE-Apache) · [LICENSE-MIT](third_party_licenses/231c837c45eb-LICENSE-MIT) |
| [derive_more](https://crates.io/crates/derive_more/2.1.1) | 2.1.1 | MIT | [LICENSE](third_party_licenses/8a35369f3ca2-LICENSE) |
| [derive_more-impl](https://crates.io/crates/derive_more-impl/2.1.1) | 2.1.1 | MIT | [LICENSE](third_party_licenses/8a35369f3ca2-LICENSE) |
| [document-features](https://crates.io/crates/document-features/0.2.12) | 0.2.12 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/074e6e32c86a-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/aa893340d14b-LICENSE-MIT) |
| [either](https://crates.io/crates/either/1.19.0) | 1.19.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7576269ea71f-LICENSE-MIT) |
| [equivalent](https://crates.io/crates/equivalent/1.0.3) | 1.0.3 | Apache-2.0 OR MIT | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7365cc8878a1-LICENSE-MIT) |
| [errno](https://crates.io/crates/errno/0.3.15) | 0.3.15 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/8764a5976757-LICENSE-MIT) |
| [fdeflate](https://crates.io/crates/fdeflate/0.3.7) | 0.3.7 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/c77a4cf9da72-LICENSE-MIT) |
| [filedescriptor](https://crates.io/crates/filedescriptor/0.8.3) | 0.8.3 | MIT | [LICENSE.md](third_party_licenses/191c46fcf520-LICENSE.md) |
| [flate2](https://crates.io/crates/flate2/1.1.11) | 1.1.11 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/025436edff4c-LICENSE-MIT) |
| [foldhash](https://crates.io/crates/foldhash/0.2.0) | 0.2.0 | Zlib | [LICENSE](third_party_licenses/b1181a40b2a7-LICENSE) |
| [hashbrown](https://crates.io/crates/hashbrown/0.17.2) | 0.17.2 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/ff8f68cb076c-LICENSE-MIT) |
| [heck](https://crates.io/crates/heck/0.5.0) | 0.5.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7b63ecd5f190-LICENSE-MIT) |
| [ident_case](https://crates.io/crates/ident_case/1.0.1) | 1.0.1 | MIT/Apache-2.0 | [LICENSE](third_party_licenses/508a77d2e7b5-LICENSE) |
| [image](https://crates.io/crates/image/0.25.10) | 0.25.10 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/c77a4cf9da72-LICENSE-MIT) |
| [indoc](https://crates.io/crates/indoc/2.0.9) | 2.0.9 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [instability](https://crates.io/crates/instability/0.3.14) | 0.3.14 | MIT | [LICENSE.md](third_party_licenses/0352320d9929-LICENSE.md) |
| [itertools](https://crates.io/crates/itertools/0.14.0) | 0.14.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7576269ea71f-LICENSE-MIT) |
| [itoa](https://crates.io/crates/itoa/1.0.19) | 1.0.19 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [kasuari](https://crates.io/crates/kasuari/0.4.13) | 0.4.13 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/000b4962e6b2-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/74a705618923-LICENSE-MIT) |
| [libc](https://crates.io/crates/libc/0.2.192) | 0.2.192 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/123a331b5dbf-LICENSE-MIT) |
| [line-clipping](https://crates.io/crates/line-clipping/0.3.8) | 0.3.8 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/86f2767527a0-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/520a93f9b172-LICENSE-MIT) |
| [linux-raw-sys](https://crates.io/crates/linux-raw-sys/0.12.1) | 0.12.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [COPYRIGHT](third_party_licenses/3290ae0fbc9d-COPYRIGHT) · [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-Apache-2.0_WITH_LLVM-exception](third_party_licenses/268872b9816f-LICENSE-Apache-2.0_WITH_LLVM-exception) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [litrs](https://crates.io/crates/litrs/1.1.0) | 1.1.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7dc1552e88f4-LICENSE-MIT) |
| [lock_api](https://crates.io/crates/lock_api/0.4.14) | 0.4.14 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/c9a75f18b9ab-LICENSE-MIT) |
| [lofty](https://crates.io/crates/lofty/0.26.0) | 0.26.0 | MIT OR Apache-2.0 | [LICENSE-MIT](third_party_licenses/0884e92e74c0-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/33ee463a651c-LICENSE-APACHE) · [pinned upstream](https://github.com/Serial-ATA/lofty-rs/tree/bdd04c1ee9e89ed1972a8eb9bf6320746748f896) |
| [lofty_attr](https://crates.io/crates/lofty_attr/0.14.0) | 0.14.0 | MIT OR Apache-2.0 | [LICENSE-MIT](third_party_licenses/0884e92e74c0-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/33ee463a651c-LICENSE-APACHE) · [pinned upstream](https://github.com/Serial-ATA/lofty-rs/tree/2e7481b7d6fcea998e69be8e8d27ed9fab4910a9) |
| [log](https://crates.io/crates/log/0.4.35) | 0.4.35 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6485b8ed310d-LICENSE-MIT) |
| [lru](https://crates.io/crates/lru/0.18.5) | 0.18.5 | MIT | [LICENSE](third_party_licenses/061dc50af2cd-LICENSE) |
| [memchr](https://crates.io/crates/memchr/2.8.4) | 2.8.4 | Unlicense OR MIT | [COPYING](third_party_licenses/01c266bced4a-COPYING) · [LICENSE-MIT](third_party_licenses/0f96a83840e1-LICENSE-MIT) · [UNLICENSE](third_party_licenses/7e12e5df4bae-UNLICENSE) |
| [miniz_oxide](https://crates.io/crates/miniz_oxide/0.8.9) | 0.8.9 | MIT OR Zlib OR Apache-2.0 | [LICENSE](third_party_licenses/4108245a1f2d-LICENSE) · [LICENSE-APACHE.md](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT.md](third_party_licenses/799e9ca9d179-LICENSE-MIT.md) · [LICENSE-ZLIB.md](third_party_licenses/0a54e647fe54-LICENSE-ZLIB.md) |
| [miniz_oxide](https://crates.io/crates/miniz_oxide/0.9.1) | 0.9.1 | MIT OR Zlib OR Apache-2.0 | [LICENSE](third_party_licenses/4108245a1f2d-LICENSE) · [LICENSE-APACHE.md](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT.md](third_party_licenses/799e9ca9d179-LICENSE-MIT.md) · [LICENSE-ZLIB.md](third_party_licenses/0a54e647fe54-LICENSE-ZLIB.md) |
| [mio](https://crates.io/crates/mio/1.2.6) | 1.2.6 | MIT | [LICENSE](third_party_licenses/07919255c7e0-LICENSE) |
| [moxcms](https://crates.io/crates/moxcms/0.8.2) | 0.8.2 | BSD-3-Clause OR Apache-2.0 | [LICENSE-APACHE.md](third_party_licenses/90bf2d659c43-LICENSE-APACHE.md) · [LICENSE.md](third_party_licenses/2aa92cada643-LICENSE.md) |
| [num-conv](https://crates.io/crates/num-conv/0.2.2) | 0.2.2 | MIT OR Apache-2.0 | [LICENSE-Apache](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/e2e245f2b566-LICENSE-MIT) |
| [num-traits](https://crates.io/crates/num-traits/0.2.19) | 0.2.19 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6485b8ed310d-LICENSE-MIT) |
| [num_threads](https://crates.io/crates/num_threads/0.1.8) | 0.1.8 | MIT OR Apache-2.0 | [LICENSE-Apache](third_party_licenses/c69b72788ec2-LICENSE-Apache) · [LICENSE-MIT](third_party_licenses/b4bf94a9fceb-LICENSE-MIT) |
| [ogg_pager](https://crates.io/crates/ogg_pager/0.8.0) | 0.8.0 | MIT OR Apache-2.0 | [LICENSE-MIT](third_party_licenses/0884e92e74c0-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/33ee463a651c-LICENSE-APACHE) · [pinned upstream](https://github.com/Serial-ATA/lofty-rs/tree/0c9c8222fb78d870b3b7068645197cc16c63560d) |
| [parking_lot](https://crates.io/crates/parking_lot/0.12.5) | 0.12.5 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/c9a75f18b9ab-LICENSE-MIT) |
| [parking_lot_core](https://crates.io/crates/parking_lot_core/0.9.12) | 0.9.12 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/c9a75f18b9ab-LICENSE-MIT) |
| [paste](https://crates.io/crates/paste/1.0.15) | 1.0.15 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [png](https://crates.io/crates/png/0.18.1) | 0.18.1 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/eaf40297c75d-LICENSE-MIT) |
| [powerfmt](https://crates.io/crates/powerfmt/0.2.1) | 0.2.1 | MIT OR Apache-2.0 | [LICENSE-Apache](third_party_licenses/155420c6403d-LICENSE-Apache) · [LICENSE-MIT](third_party_licenses/070dbc7dda03-LICENSE-MIT) |
| [proc-macro2](https://crates.io/crates/proc-macro2/1.0.107) | 1.0.107 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [pxfm](https://crates.io/crates/pxfm/0.2.2) | 0.2.2 | BSD-3-Clause OR Apache-2.0 | [LICENSE-APACHE.md](third_party_licenses/90bf2d659c43-LICENSE-APACHE.md) · [LICENSE.md](third_party_licenses/2aa92cada643-LICENSE.md) |
| [quote](https://crates.io/crates/quote/1.0.47) | 1.0.47 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [ratatui](https://crates.io/crates/ratatui/0.30.2) | 0.30.2 | MIT | [LICENSE](third_party_licenses/50eb43e8d742-LICENSE) |
| [ratatui-core](https://crates.io/crates/ratatui-core/0.1.2) | 0.1.2 | MIT | [LICENSE](third_party_licenses/50eb43e8d742-LICENSE) |
| [ratatui-crossterm](https://crates.io/crates/ratatui-crossterm/0.1.2) | 0.1.2 | MIT | [LICENSE](third_party_licenses/50eb43e8d742-LICENSE) |
| [ratatui-macros](https://crates.io/crates/ratatui-macros/0.7.2) | 0.7.2 | MIT | [LICENSE](third_party_licenses/e43659b17e78-LICENSE) |
| [ratatui-widgets](https://crates.io/crates/ratatui-widgets/0.3.2) | 0.3.2 | MIT | [LICENSE](third_party_licenses/50eb43e8d742-LICENSE) |
| [rustc_version](https://crates.io/crates/rustc_version/0.4.1) | 0.4.1 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/c9a75f18b9ab-LICENSE-MIT) |
| [rustix](https://crates.io/crates/rustix/1.1.6) | 1.1.6 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | [COPYRIGHT](third_party_licenses/377c2e7c5325-COPYRIGHT) · [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-Apache-2.0_WITH_LLVM-exception](third_party_licenses/268872b9816f-LICENSE-Apache-2.0_WITH_LLVM-exception) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [rustversion](https://crates.io/crates/rustversion/1.0.23) | 1.0.23 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [ryu](https://crates.io/crates/ryu/1.0.23) | 1.0.23 | Apache-2.0 OR BSL-1.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-BOOST](third_party_licenses/c9bff7573892-LICENSE-BOOST) |
| [scopeguard](https://crates.io/crates/scopeguard/1.2.0) | 1.2.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/fb77f0a9c53e-LICENSE-MIT) |
| [semver](https://crates.io/crates/semver/1.0.28) | 1.0.28 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [serde](https://crates.io/crates/serde/1.0.230) | 1.0.230 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [serde_core](https://crates.io/crates/serde_core/1.0.230) | 1.0.230 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [serde_derive](https://crates.io/crates/serde_derive/1.0.230) | 1.0.230 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [serde_json](https://crates.io/crates/serde_json/1.0.157) | 1.0.157 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [serde_spanned](https://crates.io/crates/serde_spanned/1.1.3) | 1.1.3 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/249fdb669446-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6efb0476a1cc-LICENSE-MIT) |
| [signal-hook](https://crates.io/crates/signal-hook/0.3.18) | 0.3.18 | Apache-2.0/MIT | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/503558bfefe6-LICENSE-MIT) |
| [signal-hook-mio](https://crates.io/crates/signal-hook-mio/0.2.5) | 0.2.5 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/503558bfefe6-LICENSE-MIT) |
| [signal-hook-registry](https://crates.io/crates/signal-hook-registry/1.4.9) | 1.4.9 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/503558bfefe6-LICENSE-MIT) |
| [simd-adler32](https://crates.io/crates/simd-adler32/0.3.10) | 0.3.10 | MIT | [LICENSE.md](third_party_licenses/42a35170233e-LICENSE.md) |
| [smallvec](https://crates.io/crates/smallvec/1.16.7) | 1.16.7 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/0b28172679e0-LICENSE-MIT) |
| [static_assertions](https://crates.io/crates/static_assertions/1.1.0) | 1.1.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/cfc7749b96f6-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/ea084a2373eb-LICENSE-MIT) |
| [strsim](https://crates.io/crates/strsim/0.11.1) | 0.11.1 | MIT | [LICENSE](third_party_licenses/1e697ce8d214-LICENSE) |
| [strum](https://crates.io/crates/strum/0.28.0) | 0.28.0 | MIT | [LICENSE](third_party_licenses/8bce3b45e49e-LICENSE) |
| [strum_macros](https://crates.io/crates/strum_macros/0.28.0) | 0.28.0 | MIT | [LICENSE](third_party_licenses/8bce3b45e49e-LICENSE) |
| [syn](https://crates.io/crates/syn/2.0.119) | 2.0.119 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [syn](https://crates.io/crates/syn/3.0.10) | 3.0.10 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [thiserror](https://crates.io/crates/thiserror/1.0.69) | 1.0.69 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [thiserror](https://crates.io/crates/thiserror/2.0.21) | 2.0.21 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [thiserror-impl](https://crates.io/crates/thiserror-impl/1.0.69) | 1.0.69 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [thiserror-impl](https://crates.io/crates/thiserror-impl/2.0.21) | 2.0.21 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [time](https://crates.io/crates/time/0.3.55) | 0.3.55 | MIT OR Apache-2.0 | [LICENSE-Apache](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/2537228d9a1b-LICENSE-MIT) |
| [time-core](https://crates.io/crates/time-core/0.1.9) | 0.1.9 | MIT OR Apache-2.0 | [LICENSE-Apache](third_party_licenses/0d542e0c8804-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/2537228d9a1b-LICENSE-MIT) |
| [toml](https://crates.io/crates/toml/1.2.3+spec-1.1.0) | 1.2.3+spec-1.1.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/249fdb669446-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6efb0476a1cc-LICENSE-MIT) |
| [toml_datetime](https://crates.io/crates/toml_datetime/1.1.3+spec-1.1.0) | 1.1.3+spec-1.1.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/249fdb669446-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6efb0476a1cc-LICENSE-MIT) |
| [toml_parser](https://crates.io/crates/toml_parser/1.1.7+spec-1.1.0) | 1.1.7+spec-1.1.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/249fdb669446-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6efb0476a1cc-LICENSE-MIT) |
| [toml_writer](https://crates.io/crates/toml_writer/1.2.0+spec-1.1.0) | 1.2.0+spec-1.1.0 | MIT OR Apache-2.0 | [LICENSE-APACHE](third_party_licenses/249fdb669446-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/6efb0476a1cc-LICENSE-MIT) |
| [unicode-ident](https://crates.io/crates/unicode-ident/1.0.27) | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 | [LICENSE-APACHE](third_party_licenses/62c7a1e35f56-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) · [LICENSE-UNICODE](third_party_licenses/f7db81051789-LICENSE-UNICODE) |
| [unicode-segmentation](https://crates.io/crates/unicode-segmentation/1.14.0) | 1.14.0 | MIT OR Apache-2.0 | [COPYRIGHT](third_party_licenses/23860c2a7b5d-COPYRIGHT) · [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7b63ecd5f190-LICENSE-MIT) |
| [unicode-truncate](https://crates.io/crates/unicode-truncate/2.0.1) | 2.0.1 | MIT OR Apache-2.0 | [COPYRIGHT](third_party_licenses/23860c2a7b5d-COPYRIGHT) · [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/fa226a5c235d-LICENSE-MIT) |
| [unicode-width](https://crates.io/crates/unicode-width/0.2.3) | 0.2.3 | MIT OR Apache-2.0 | [COPYRIGHT](third_party_licenses/23860c2a7b5d-COPYRIGHT) · [LICENSE-APACHE](third_party_licenses/a60eea817514-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/7b63ecd5f190-LICENSE-MIT) |
| [winnow](https://crates.io/crates/winnow/1.0.5) | 1.0.5 | MIT | [LICENSE-MIT](third_party_licenses/cb5aedb296c5-LICENSE-MIT) |
| [zmij](https://crates.io/crates/zmij/1.0.23) | 1.0.23 | MIT | [LICENSE-MIT](third_party_licenses/23f18e03dc49-LICENSE-MIT) |
| [zune-core](https://crates.io/crates/zune-core/0.5.5) | 0.5.5 | MIT OR Apache-2.0 OR Zlib | [LICENSE-APACHE](third_party_licenses/c71d239df917-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/d30047bca3b5-LICENSE-MIT) · [LICENSE-ZLIB](third_party_licenses/d201d14804d3-LICENSE-ZLIB) |
| [zune-jpeg](https://crates.io/crates/zune-jpeg/0.5.17) | 0.5.17 | MIT OR Apache-2.0 OR Zlib | [LICENSE-APACHE](third_party_licenses/c71d239df917-LICENSE-APACHE) · [LICENSE-MIT](third_party_licenses/d30047bca3b5-LICENSE-MIT) · [LICENSE-ZLIB](third_party_licenses/d201d14804d3-LICENSE-ZLIB) |

## Bundled programs (Windows / macOS parity archives)

The parity trial archives ship these unmodified third-party programs next
to Volna; each keeps its upstream license:

| Program | Version | License | Source |
| --- | --- | --- | --- |
| [mpv](https://github.com/mpv-player/mpv) | Windows: 20261108 git build · macOS: 0.42.0 | GPL-2.0-or-later | Windows binary from the [mpv-player-windows](https://sourceforge.net/projects/mpv-player-windows/) project (fetched from the maintainer's [GitHub release mirror](https://github.com/shinchiro/mpv-winbuild-cmake/releases), byte-identical to the SourceForge upload); the macOS binary is built from the v0.42.0 tag in CI |
| [WezTerm](https://github.com/wezterm/wezterm) | 20240203-110809-5046fc22 | MIT | Official Windows release archive |
| [kitty](https://github.com/kovidgoyal/kitty) | 0.51.1 | GPL-3.0-or-later | Official macOS release DMG |
| [slskd](https://github.com/slskd/slskd) | 0.26.2 | AGPL-3.0 | Official release ZIP; see [SLSKD-NOTICE.md](SLSKD-NOTICE.md) |

The macOS mpv binary statically links [FFmpeg](https://ffmpeg.org) 8.1.4
(LGPL-2.1-or-later upstream; the CI build enables GPL components, so the
combined binary is distributed under the GPL) — see
https://ffmpeg.org/legal.html. Checksums of the pinned upstream downloads
are recorded in `.github/workflows/parity.yml`.

## Optional Linux Soulseek companion

The separate, unmodified slskd 0.26.2 executable is downloaded from its
upstream release by `packaging/install-soulseek-helper.sh`. Its distribution
contains the upstream license. The pinned release source and build scripts
are available at https://github.com/slskd/slskd/tree/0.26.2.

## Windows local-file spectrum fallback

The optional local decoder is built from unmodified upstream crates. Source code for the MPL-2.0 covered components is available at the exact versions linked below. The fallback is compiled for Windows and in test builds on other platforms.

| Crate | Version | Upstream license expression | Original text(s) |
| --- | --- | --- | --- |
| [arrayvec](https://crates.io/crates/arrayvec/0.7.9) | 0.7.9 | MIT OR Apache-2.0 | [LICENSE-MIT](third_party_licenses/symphonia/arrayvec-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/symphonia/arrayvec-LICENSE-APACHE) |
| [core_detect](https://crates.io/crates/core_detect/1.0.0) | 1.0.0 | MIT/Apache-2.0 | [LICENSE-MIT](third_party_licenses/symphonia/core_detect-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/symphonia/core_detect-LICENSE-APACHE) |
| [encoding_rs](https://crates.io/crates/encoding_rs/0.8.44) | 0.8.44 | (Apache-2.0 OR MIT) AND BSD-3-Clause | [LICENSE-WHATWG](third_party_licenses/symphonia/encoding_rs-LICENSE-WHATWG) · [LICENSE-MIT](third_party_licenses/symphonia/encoding_rs-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/symphonia/encoding_rs-LICENSE-APACHE) |
| [extended](https://crates.io/crates/extended/0.1.0) | 0.1.0 | MIT | [LICENSE.txt](third_party_licenses/symphonia/extended-LICENSE.txt) |
| [multiversion_no_op](https://crates.io/crates/multiversion_no_op/1.0.0) | 1.0.0 | Apache-2.0 OR MIT | [LICENSE-MIT](third_party_licenses/symphonia/multiversion_no_op-LICENSE-MIT) · [LICENSE-APACHE](third_party_licenses/symphonia/multiversion_no_op-LICENSE-APACHE) |
| [simdutf8](https://crates.io/crates/simdutf8/0.1.5) | 0.1.5 | MIT OR Apache-2.0 | [LICENSE-MIT](third_party_licenses/symphonia/simdutf8-LICENSE-MIT) · [LICENSE-Apache](third_party_licenses/symphonia/simdutf8-LICENSE-Apache) |
| [symphonia](https://crates.io/crates/symphonia/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-bundle-flac](https://crates.io/crates/symphonia-bundle-flac/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-bundle-mp3](https://crates.io/crates/symphonia-bundle-mp3/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-codec-aac](https://crates.io/crates/symphonia-codec-aac/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-codec-adpcm](https://crates.io/crates/symphonia-codec-adpcm/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-codec-alac](https://crates.io/crates/symphonia-codec-alac/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-codec-pcm](https://crates.io/crates/symphonia-codec-pcm/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-codec-vorbis](https://crates.io/crates/symphonia-codec-vorbis/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-core](https://crates.io/crates/symphonia-core/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-format-caf](https://crates.io/crates/symphonia-format-caf/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-format-isomp4](https://crates.io/crates/symphonia-format-isomp4/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-format-mkv](https://crates.io/crates/symphonia-format-mkv/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-format-ogg](https://crates.io/crates/symphonia-format-ogg/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-format-riff](https://crates.io/crates/symphonia-format-riff/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-metadata](https://crates.io/crates/symphonia-metadata/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
| [symphonia-utils-xiph](https://crates.io/crates/symphonia-utils-xiph/0.5.5) | 0.5.5 | MPL-2.0 | [MPL-2.0](third_party_licenses/symphonia/MPL-2.0.txt) |
