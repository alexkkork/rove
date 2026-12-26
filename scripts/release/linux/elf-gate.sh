#!/usr/bin/env bash
# The glibc gate for Rove's Linux downloads: which symbol versions each program
# needs from the system's libraries, checked against what Ubuntu 22.04 has.
#
#   scripts/release/linux/elf-gate.sh ARCH FILE...
#
# ARCH is x64 or arm64. Every FILE must be an ELF program or library built for
# that architecture. One line is printed per file with the highest GLIBC,
# GLIBCXX, CXXABI and GCC version it needs, then PASS or FAIL. The exit status
# is 1 if any file needs more than GLIBC 2.35, GLIBCXX 3.4.30, CXXABI 1.3.13 or
# GCC 12.0.0 (Ubuntu 22.04's glibc and GCC 12 runtime, the same limits the x64
# packages are held to), needs GLIBC_PRIVATE, is not an ELF file, or is built
# for another architecture. A file over a limit would fail to start on Ubuntu
# 22.04, Debian 12 and Mint 21 with "version GLIBC_2.xx not found".
#
# readelf reads the version sections of any architecture, so an arm64 build is
# checked here on an x64 machine without running it.
set -euo pipefail

# Highest symbol versions Ubuntu 22.04 provides (glibc 2.35, GCC 12 runtime).
LIMITS=(GLIBC=2.35 GLIBCXX=3.4.30 CXXABI=1.3.13 GCC=12.0.0)

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}" >&2
  exit 2
}

is_elf() {
  [ "$(head -c 4 "$1" 2>/dev/null | od -An -c | tr -d ' \n')" = '177ELF' ]
}

# e_machine of an ELF file (both architectures are little-endian): 62 is
# x86-64, 183 is AArch64.
elf_machine() {
  od -An -t u2 -j 18 -N 2 "$1" | tr -d ' '
}

# The symbol versions FILE needs from the libraries it links (.gnu.version_r).
elf_needs() {
  readelf -V -W "$1" 2>/dev/null | awk '
    /^Version needs section/ { on = 1; next }
    /^Version (definition|symbols) section/ { on = 0 }
    on { for (i = 1; i < NF; i++) if ($i == "Name:") print $(i + 1) }'
}

# Highest PREFIX_x.y version in the list on stdin, or "-".
highest() {
  local v
  v="$({ grep -E "^$1_[0-9]" || true; } | sed "s/^$1_//" | sort -V | tail -n 1)"
  echo "${v:--}"
}

newer_than() {
  [ "$1" != "-" ] && [ "$1" != "$2" ] &&
    [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -n 1)" = "$1" ]
}

# One report line for FILE; returns 1 if it fails any check.
check_file() {
  local file=$1 want=$2 bad=0 needs line notes="" limit name max machine
  line="$(printf '%-48s' "$(basename "$file")")"
  if ! is_elf "$file"; then
    echo "$line <- FAIL: not an ELF file"
    return 1
  fi
  machine="$(elf_machine "$file")"
  if [ "$machine" != "$want" ]; then
    bad=1
    notes+=" built for machine $machine, not $ARCH ($want);"
  fi
  needs="$(elf_needs "$file")"
  for limit in "${LIMITS[@]}"; do
    name=${limit%%=*}
    max="$(highest "$name" <<<"$needs")"
    line+="$(printf ' %-9s' "$max")"
    if newer_than "$max" "${limit#*=}"; then
      bad=1
      notes+=" $name $max > ${limit#*=};"
    fi
  done
  if grep -qx 'GLIBC_PRIVATE' <<<"$needs"; then
    bad=1
    notes+=" needs GLIBC_PRIVATE;"
  fi
  [ -z "$notes" ] || line+=" <- TOO NEW OR WRONG:${notes%;}"
  echo "$line"
  return $bad
}

[ $# -ge 2 ] || usage
ARCH=$1
shift
case "$ARCH" in
  x64) want=62 ;;
  arm64) want=183 ;;
  *) usage ;;
esac
command -v readelf >/dev/null || { echo "elf-gate: readelf (binutils) is not installed" >&2; exit 2; }

printf 'Highest symbol version each file needs (%s). Limits: %s\n\n' "$ARCH" "${LIMITS[*]}"
printf '%-48s %-9s %-9s %-9s %-9s\n' file GLIBC GLIBCXX CXXABI GCC
bad=0
for f in "$@"; do
  check_file "$f" "$want" || bad=1
done
echo
if [ $bad = 0 ]; then
  echo "PASS: every file is $ARCH and nothing needs more than ${LIMITS[*]}"
else
  echo "FAIL: the files marked above would not start on Ubuntu 22.04 $ARCH"
fi
exit $bad
