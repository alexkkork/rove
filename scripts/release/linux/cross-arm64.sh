#!/usr/bin/env bash
# Rove's command line and session worker for 64-bit ARM Linux (aarch64),
# cross-compiled on an x64 machine inside an Ubuntu 22.04 container, so they
# run on Ubuntu 22.04, Debian 12, Raspberry Pi OS (64-bit) and anything newer.
# A release made this way doesn't depend on GitHub's ARM machines
# (.github/workflows/release-linux-arm64.yml builds the same files there).
#
#   scripts/release/linux/cross-arm64.sh SOURCE_DIR OUT_DIR
#
# SOURCE_DIR is a Rove source tree, best a clean export (git archive). It is
# mounted read-only and copied inside the container; the build never writes to
# it. OUT_DIR gets:
#   rove-linux-arm64                  the CLI
#   rove-session-worker-linux-arm64   the session worker
#   rove-linux-arm64.tar.gz           both, with the data folder they need to
#                                     run scripts (cli-archive.sh next to this
#                                     script makes it)
#   SHA256SUMS.txt
#   logs/build.log  logs/glibc-check.txt  logs/build-info.txt  logs/selftest.txt
#
# The build fails if either program is not an aarch64 ELF file or needs a
# symbol version newer than Ubuntu 22.04 has (elf-gate.sh next to this
# script): GLIBC 2.35, GLIBCXX 3.4.30, CXXABI 1.3.13, GCC 12.0.0.
#
# How: the aarch64 gcc driver links with Rust's own LLD (as rustc links x64
# Linux by default), clang --target=aarch64-unknown-linux-gnu compiles the C
# and C++ parts (Luau through CMake, rbx-rtcio's TLS shim, mimalloc, ring), as
# the x64 build uses clang for Luau; OpenSSL 3.5 is built for linux-aarch64 in
# the image, configured like .github/actions/openssl. The image comes from the
# Dockerfile at the end of this script, built on first use and again whenever
# that text changes. Downloads and the cargo target dirs are kept in docker
# volumes named rove-linux-arm64-*; building the same tree again reuses what it
# compiled.
#
# Then, when this machine can run aarch64 programs (a qemu-aarch64 binfmt
# handler, for example from `docker run --privileged --rm tonistiigi/binfmt
# --install arm64`), the archive is unpacked in a clean arm64 Ubuntu 22.04
# container with no source tree, the CLI runs the sandbox scripts the Windows
# package is tested with and the worker starts. Without a handler that step is
# skipped and logs/selftest.txt says so.
#
# Environment:
#   JOBS=6            cargo jobs
#   MEMORY=16g        container memory limit
#   MEMORY_SWAP=24g   container memory + swap limit
#   FRESH=1           empty the cached cargo target dirs first
#   SELFTEST=auto     1: fail when the self-test can't run; 0: skip it
#   SOURCE_LABEL=...  what to call the source in logs/build-info.txt
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET=aarch64-unknown-linux-gnu
RELEASE_FILES=(rove-linux-arm64 rove-session-worker-linux-arm64 rove-linux-arm64.tar.gz)
VOLUMES=(
  rove-linux-arm64-cargo-registry:/opt/cargo/registry
  rove-linux-arm64-cargo-git:/opt/cargo/git
  rove-linux-arm64-target:/cache/target
)
# Sandbox scripts (no game joined; rust-host-smoke asks Roblox's web API for a
# product): the snapshot each one runs against, and extra flags. Not
# animation-poses-smoke: under QEMU its setup takes about 230 ms instead of the
# 2 ms it takes natively, long enough for the engine to step a frame in the
# middle of it, so its "frame order" check fails here (the x64 build under the
# same emulation took 109 ms and passed). The GitHub workflow runs it on real
# arm64 machines.
SELFTESTS=(
  "world_snapshot.json rust-host-smoke.luau"
  "world_snapshot.json text-service-smoke.luau --content-root /fixtures"
  "world_snapshot.json spatial-query-smoke.luau"
  "world_snapshot.json model-pivots-smoke.luau"
  "camera_projection_snapshot.json camera-projection-smoke.luau"
)

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
  exit 2
}

dockerfile() {
  cat <<'DOCKERFILE'
# Cross build environment for Rove's aarch64 CLI and session worker.
FROM --platform=linux/amd64 ubuntu:22.04

ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y \
      build-essential clang cmake pkg-config perl curl ca-certificates git file xz-utils \
      gcc-aarch64-linux-gnu g++-aarch64-linux-gnu binutils-aarch64-linux-gnu libc6-dev-arm64-cross \
 && rm -rf /var/lib/apt/lists/*

# OpenSSL 3.5 static for the rbx-rtcio QUIC/TLS shim (and native-tls), for
# aarch64, configured like .github/actions/openssl.
ARG OPENSSL_VERSION=3.5.0
ARG OPENSSL_SHA256=344d0a79f1a9b08029b0744e2cc401a43f9c90acd1044d09a530b4885a8e9fc0
ENV RBX_OPENSSL_DIR=/opt/openssl-${OPENSSL_VERSION}-aarch64
RUN curl -fsSL "https://github.com/openssl/openssl/releases/download/openssl-${OPENSSL_VERSION}/openssl-${OPENSSL_VERSION}.tar.gz" -o /tmp/openssl.tar.gz \
 && echo "${OPENSSL_SHA256}  /tmp/openssl.tar.gz" | sha256sum -c - \
 && mkdir /tmp/osslsrc \
 && tar -xzf /tmp/openssl.tar.gz -C /tmp/osslsrc --strip-components=1 \
 && cd /tmp/osslsrc \
 && ./Configure linux-aarch64 --cross-compile-prefix=aarch64-linux-gnu- \
      no-shared no-tests no-docs no-legacy no-module no-apps --prefix="${RBX_OPENSSL_DIR}" \
 && nice -n 10 make -j6 \
 && make install_sw \
 && cd / \
 && rm -rf /tmp/osslsrc /tmp/openssl.tar.gz \
 && test -s "${RBX_OPENSSL_DIR}/include/openssl/evp.h" \
 && test -s "${RBX_OPENSSL_DIR}/lib/libssl.a" \
 && test -s "${RBX_OPENSSL_DIR}/lib/libcrypto.a"

# Rust, pinned like the CI workflows, with the aarch64 standard library.
ARG RUST_VERSION=1.92.0
ARG RUSTUP_VERSION=1.29.4
ARG RUSTUP_SHA256=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13
ENV RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/opt/cargo
RUN curl -fsSL "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/x86_64-unknown-linux-gnu/rustup-init" -o /tmp/rustup-init \
 && echo "${RUSTUP_SHA256}  /tmp/rustup-init" | sha256sum -c - \
 && chmod +x /tmp/rustup-init \
 && /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain "${RUST_VERSION}" \
      --target aarch64-unknown-linux-gnu \
 && rm /tmp/rustup-init

# clang looks for its linker and binutils under the target triple it is given,
# and the cc crate gives it Rust's aarch64-unknown-linux-gnu. Ubuntu names the
# cross tools aarch64-linux-gnu-*; without these names clang falls back to the
# x64 ld (CMake's compiler check fails with "unrecognised emulation mode").
RUN for t in ld ld.bfd ar as nm objcopy objdump ranlib readelf strip; do \
      ln -s "/usr/bin/aarch64-linux-gnu-$t" "/usr/local/bin/aarch64-unknown-linux-gnu-$t"; \
    done

# The cross settings. Cargo links with the aarch64 gcc driver and Rust's own
# LLD, the linker rustc uses by default for x64 Linux since Rust 1.90 (the x64
# release is linked by it): GNU ld would need the crates in another order, as
# mlua's references to Luau come after rove-runtime-sys, which carries Luau.
# The cc and cmake crates compile C/C++ for the target with clang
# (rove-runtime-sys's build.rs picks clang for Luau, as on x64, and takes the
# target flags from these); openssl-sys links the static OpenSSL above. Host
# build scripts keep the normal compilers and linker. CMAKE overrides the Mac
# path in the repo's .cargo/config.toml.
ENV PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=lld -C link-arg=-B/opt/rustup/toolchains/1.92.0-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld" \
    CC_aarch64_unknown_linux_gnu=clang \
    CXX_aarch64_unknown_linux_gnu=clang++ \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_DIR=/opt/openssl-3.5.0-aarch64 \
    AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_STATIC=1 \
    CMAKE=/usr/bin/cmake \
    CARGO_INCREMENTAL=0 \
    CARGO_TERM_COLOR=never

RUN rustc --version && cargo --version && rustup target list --installed \
 && clang --version | head -1 && aarch64-linux-gnu-gcc --version | head -1 && cmake --version | head -1
DOCKERFILE
}

# ------------------------------------------------------- inside the container

step() {
  echo "== $(date -u +%H:%M:%S) $*"
}

inside() {
  local work=/work/src stage=/work/stage tgt=/cache/target status hash when
  export CARGO_BUILD_JOBS="${JOBS:-6}"
  trap 'chown -R "${HOST_UID:-0}:${HOST_GID:-0}" /out || true' EXIT
  mkdir -p /out/logs

  step "copying the source tree"
  rm -rf "$work" "$stage" && mkdir -p "$work" "$stage"
  tar -C /src --exclude=./.git --exclude=node_modules --exclude=./target \
      --exclude=./terminal/target --exclude=./rust-client/target \
      --exclude=./desktop/src-tauri/target --exclude=./desktop/dist \
      -cf - . | tar -C "$work" --no-same-owner -xf -
  cd "$work"
  # Cargo decides what to rebuild from mtimes: the same tree as the last build
  # gets that build's mtimes back, any other tree fresh ones (as build.sh does).
  hash="$(find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -c 1-64)"
  if [ -f "$tgt/source-stamp" ] && [ "$(cut -d ' ' -f 1 "$tgt/source-stamp")" = "$hash" ]; then
    when="$(cut -d ' ' -f 2- "$tgt/source-stamp")"
    echo "same source as the last build ($hash): reusing what it compiled"
  else
    when="$(date -u '+%Y-%m-%d %H:%M:%S')"
    mkdir -p "$tgt" && echo "$hash $when" > "$tgt/source-stamp"
  fi
  find . -exec touch -h -d "$when UTC" {} +

  step "session worker ($TARGET)"
  CARGO_TARGET_DIR=$tgt/terminal cargo build --release --locked --target "$TARGET" \
      --manifest-path terminal/Cargo.toml --features embedded-worker

  step "rove CLI ($TARGET)"
  CARGO_TARGET_DIR=$tgt/rust-client cargo build --release --locked --target "$TARGET" \
      --manifest-path rust-client/Cargo.toml --bin rove

  step "checking architecture and symbol versions"
  cp "$tgt/rust-client/$TARGET/release/rove" "$stage/rove-linux-arm64"
  cp "$tgt/terminal/$TARGET/release/rove-terminal" "$stage/rove-session-worker-linux-arm64"
  set +e
  bash /rove-build/elf-gate.sh arm64 "$stage/rove-linux-arm64" "$stage/rove-session-worker-linux-arm64" \
    > /out/logs/glibc-check.txt
  status=$?
  set -e
  cat /out/logs/glibc-check.txt
  {
    echo "built:   $(date -u '+%Y-%m-%d %H:%M:%S UTC')"
    echo "source:  ${SOURCE_LABEL:-unknown}"
    echo "target:  $TARGET (cross from $(uname -m))"
    echo "image:   ${IMAGE_TAG:-unknown} ($(. /etc/os-release && echo "$PRETTY_NAME"), $(ldd --version | head -n 1))"
    echo "rustc:   $(rustc --version)"
    echo "cc:      $(clang --version | head -n 1); linker $(aarch64-linux-gnu-gcc --version | head -n 1)"
    echo "openssl: $(sed -n 's/^# *define OPENSSL_FULL_VERSION_STR "\(.*\)"/\1/p' "$RBX_OPENSSL_DIR/include/openssl/opensslv.h") static, $RBX_OPENSSL_DIR"
    echo "check:   $(tail -n 1 /out/logs/glibc-check.txt)"
  } > /out/logs/build-info.txt
  if [ "$status" != 0 ]; then
    echo "== the release files were not written: see logs/glibc-check.txt" >&2
    return 1
  fi

  step "command-line archive"
  SOURCE_DATE_EPOCH="$(date -u -d "$when UTC" +%s)" bash /rove-build/cli-archive.sh "$work" \
      "$stage/rove-linux-arm64" "$stage/rove-session-worker-linux-arm64" \
      "$stage/rove-linux-arm64.tar.gz" rove-linux-arm64

  install -m 0755 "$stage/rove-linux-arm64" "$stage/rove-session-worker-linux-arm64" /out/
  install -m 0644 "$stage/rove-linux-arm64.tar.gz" /out/
  (cd /out && sha256sum "${RELEASE_FILES[@]}" > SHA256SUMS.txt)
  step "done"
  (cd /out && ls -l "${RELEASE_FILES[@]}" SHA256SUMS.txt && cat SHA256SUMS.txt)
}

# ------------------------------------------------------------- on the host

can_run_arm64() {
  local f
  for f in /proc/sys/fs/binfmt_misc/qemu-aarch64 /proc/sys/fs/binfmt_misc/aarch64; do
    [ -f "$f" ] && [ "$(head -n 1 "$f")" = enabled ] && return 0
  done
  return 1
}

# The archive, unpacked in a clean arm64 Ubuntu 22.04 container without a source
# tree, runs the offline sandbox scripts. Returns 1 if one fails.
selftest() {
  local src=$1 out=$2 log=$2/logs/selftest.txt tmp line snap script extra status=0
  if [ "${SELFTEST:-auto}" = 0 ]; then
    echo "skipped (SELFTEST=0)" > "$log"
    return 0
  fi
  if ! can_run_arm64; then
    {
      echo "skipped: this machine has no qemu-aarch64 binfmt handler, so it can't run aarch64 programs."
      echo "Register one (free) with: docker run --privileged --rm tonistiigi/binfmt --install arm64"
    } > "$log"
    cat "$log"
    [ "${SELFTEST:-auto}" != 1 ]
    return
  fi
  tmp="$(mktemp -d)"
  tar -C "$tmp" -xzf "$out/rove-linux-arm64.tar.gz"
  {
    echo "rove-linux-arm64.tar.gz unpacked in a clean arm64 ubuntu:22.04 container (qemu user mode), no source tree:"
    for line in "${SELFTESTS[@]}"; do
      read -r snap script extra <<<"$line"
      echo "-- rove run --snapshot $snap --script $script ${extra:-}"
      # shellcheck disable=SC2086 # extra is one or two words on purpose
      if docker run --rm --platform linux/arm64 \
           -v "$tmp/rove-linux-arm64:/opt/rove:ro" -v "$src/tests/fixtures:/fixtures:ro" \
           -v "$src/examples:/examples:ro" -w /tmp ubuntu:22.04 \
           /opt/rove/rove run --snapshot "/fixtures/$snap" --script "/examples/$script" ${extra:-} --json \
           > "$tmp/run.json" 2>&1; then
        echo "ok ($(wc -c < "$tmp/run.json") bytes of output)"
      else
        echo "FAILED:"
        head -c 2000 "$tmp/run.json"
        echo
        status=1
      fi
    done
    echo "-- rove-session-worker --help"
    if docker run --rm --platform linux/arm64 -v "$tmp/rove-linux-arm64:/opt/rove:ro" ubuntu:22.04 \
         /opt/rove/rove-session-worker --help 2>&1 | head -n 1 | grep 'rove terminal'; then
      echo ok
    else
      echo "FAILED: the worker did not start"
      status=1
    fi
    [ $status = 0 ] && echo "PASS" || echo "FAIL"
  } > "$log" 2>&1
  rm -rf "$tmp"
  cat "$log"
  return $status
}

host() {
  [ $# -eq 2 ] || usage
  local src out image start status v vols=()
  src="$(cd "$1" && pwd)"
  mkdir -p "$2"
  out="$(cd "$2" && pwd)"
  if [ ! -f "$src/terminal/Cargo.toml" ] || [ ! -f "$src/rust-client/Cargo.toml" ]; then
    echo "$src does not look like a Rove source tree" >&2
    exit 2
  fi

  image="rove-linux-cross-arm64:$(dockerfile | sha256sum | cut -c 1-12)"
  if ! docker image inspect "$image" >/dev/null 2>&1; then
    echo "== building the image $image"
    dockerfile | docker build --platform linux/amd64 -t "$image" -
  fi
  if [ "${FRESH:-0}" = 1 ]; then
    docker volume rm rove-linux-arm64-target >/dev/null 2>&1 || true
  fi
  for v in "${VOLUMES[@]}"; do vols+=(-v "$v"); done

  mkdir -p "$out/logs"
  for v in "${RELEASE_FILES[@]}" SHA256SUMS.txt; do rm -f "$out/$v"; done
  start=$SECONDS
  set +e
  docker run --rm --init --platform linux/amd64 \
    --memory="${MEMORY:-16g}" --memory-swap="${MEMORY_SWAP:-24g}" \
    -e JOBS="${JOBS:-6}" -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    -e IMAGE_TAG="$image" -e SOURCE_LABEL="${SOURCE_LABEL:-$src}" \
    -v "$src:/src:ro" -v "$out:/out" -v "$HERE:/rove-build:ro" "${vols[@]}" \
    "$image" nice -n 10 bash /rove-build/cross-arm64.sh --inside 2>&1 | tee "$out/logs/build.log.tmp"
  status=${PIPESTATUS[0]}
  set -e
  mv -f "$out/logs/build.log.tmp" "$out/logs/build.log"
  if [ "$status" = 0 ]; then
    echo "== self-test" | tee -a "$out/logs/build.log"
    selftest "$src" "$out" >> "$out/logs/build.log" 2>&1 || status=1
    tail -n 1 "$out/logs/selftest.txt"
  fi
  echo "== exit $status after $(( (SECONDS - start) / 60 )) min $(( (SECONDS - start) % 60 )) s" | tee -a "$out/logs/build.log"
  exit "$status"
}

if [ "${1:-}" = "--inside" ]; then
  inside
else
  host "$@"
fi
