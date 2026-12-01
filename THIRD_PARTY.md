# third-party code

the original notices stay with the files:

- `vendor/Tovek/LICENSE.txt`: MIT notice for the optional Tovek decompiler. `vendor/decompiler-installation.json` records the locally validated revision and checksum; the backend executable is not bundled.
- `vendor/luau`: official luau vm and compiler; `LICENSE.txt` and `lua_LICENSE.txt`.
- `rust-runtime-sys/vendor/mlua-sys`: pinned rust ffi dependency, mit license; the small compatibility change is documented in `PATCHES.md`.
- `rust-runtime-sys/vendor/luau-Require`: optional official luau require library, with its own license and pinned source record.
- `vendor/lz4`: lz4 sources, licence and provenance.
- `vendor/wtransport` and `vendor/wtransport-proto`: transport dependencies, with their upstream licences.
- `runtime/vendor`: nlohmann json and the archived core-scripts fixture, with their licences and provenance.
- `vendor/roblox-player-scripts-745`: pinned client-tracker sources and bytecode fixtures. `provenance.json` records where each source came from; `bytecode-v6-manifest.json` records the compiled fixtures.
- `ui/assets`: asset origins are recorded in `provenance.json`. the viewer bundles retain their dependency notices.
- `tests/fixtures/fonts`: noto sans and noto naskh arabic test fonts, sil open font license 1.1. `OFL.txt` and `README.md` contain the license, source paths and file hashes. the fixture alias is only for tests; these are not roblox fonts.

the cargo and npm lockfiles pin the other dependencies. this folder doesn't change the licences or ownership of upstream files.

the rust host uses rustcrypto's aes, block modes, aes-gcm, and hash implementations on every platform. their cargo packages retain their mit/apache-2.0 licences; no separately installed openssl provider is used for these luau helpers.

portable font measurement uses harfrust (mit), unicode-bidi and unicode-script (mit/apache-2.0), unicode-linebreak (apache-2.0), and unicode-segmentation (mit/apache-2.0). versions are pinned in `rust-client/Cargo.lock`; the windows package includes the dependency notices.

animation assets use rojo's rbx-dom libraries (mit), xml-rs and flate2 through cargo. their pinned packages and notices are included with the windows build. the animation test fixture is authored for this project.

- `rust-client/vendor/libmimalloc-sys`: pinned MIT allocator dependency. `ROVE-PATCH.md` documents the macOS page reclamation changes; upstream licenses remain alongside the sources.

- `vendor/quinn-proto`: pinned Quinn protocol 0.11.19, MIT/Apache-2.0. `ROVE-PATCH.md` documents the optional per-connection datagram delivery observer.

## UniversalSynSaveInstance

`vendor/universal-syn-save-instance/saveinstance.luau`, unmodified, from
https://codeberg.org/phoriah/UniversalSynSaveInstance (commit 6639321110d3) by phoriah and
contributors. GNU Affero General Public License v3.0 (`vendor/universal-syn-save-instance/LICENSE`).
Its helper modules `SomeHub-*.luau` come from https://codeberg.org/phoriah/SomeHub
(commit ba076d029a9b) under CC0 1.0 (`vendor/universal-syn-save-instance/SomeHub-LICENSE`).
