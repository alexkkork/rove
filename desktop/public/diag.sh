#!/bin/bash
# Rove diagnostics (macOS and Linux). Run it with:
#   curl -fsSL https://play.rove.wtf/diag.sh | bash
# It writes one file, rove-diagnostics-<date>.json, on your Desktop (or in
# Downloads) and shows it in Finder or your file manager. Drop that file on
# https://play.rove.wtf/report and the report fills itself in.
#
# What it collects: your system (OS version, chip, memory, free disk), whether
# Rove is installed and running and its version, the size of Rove's own files,
# Rove's recent crash reports, and whether Rove's and Roblox's servers answer.
# What it never reads: your accounts, cookies, passwords, scripts, browser or
# anything outside Rove. Your user name and home folder are blanked out.
# Nothing is sent anywhere: you choose whether to upload the file.
set -u
LC_ALL=C
now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
stamp=$(date +%Y%m%d-%H%M)
me=$(id -un 2>/dev/null || echo "")

# JSON string escaping; also blanks the home folder and user name, and any
# Roblox sign-in cookie that might be in a crash report.
jstr() {
  local s=$1
  s=${s//$HOME/\~}
  if [ -n "$me" ]; then s=${s//\/Users\/$me/\/Users\/<user>}; s=${s//\/home\/$me/\/home\/<user>}; fi
  s=$(printf '%s' "$s" | sed -E 's/_\|WARNING:-DO-NOT-SHARE-THIS[^"[:space:]]*/<removed>/g; s/\.ROBLOSECURITY[=:][^;"[:space:]]*/.ROBLOSECURITY=<removed>/g')
  s=${s//\\/\\\\}
  s=${s//\"/\\\"}
  s=${s//$'\t'/\\t}
  s=${s//$'\r'/}
  s=$(printf '%s' "$s" | tr -d '\000-\010\013\014\016-\037' | awk 'BEGIN{ORS="\\n"} {print}')
  s=${s%\\n}
  printf '"%s"' "$s"
}
num() { case "${1:-}" in ''|*[!0-9.]*) printf 'null' ;; *) printf "%s" "${1:-}" ;; esac; }
bool() { if [ "${1:-}" = 1 ]; then printf true; else printf false; fi; }

os=$(uname -s)
if [ "$os" = Darwin ]; then
  platform=macos
  os_name="macOS $(sw_vers -productVersion 2>/dev/null) ($(sw_vers -buildVersion 2>/dev/null))"
  cpu=$(sysctl -n machdep.cpu.brand_string 2>/dev/null)
  mem=$(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1048576 ))
  app=""
  for a in "/Applications/Rove.app" "$HOME/Applications/Rove.app"; do [ -d "$a" ] && app=$a && break; done
  version=""
  [ -n "$app" ] && version=$(defaults read "$app/Contents/Info.plist" CFBundleShortVersionString 2>/dev/null)
  data="$HOME/Library/Application Support/wtf.rove.desktop"
  crashdir="$HOME/Library/Logs/DiagnosticReports"
  out_dir="$HOME/Desktop"
else
  platform=linux
  os_name=$( (. /etc/os-release 2>/dev/null && echo "$PRETTY_NAME") || uname -sr)
  os_name="$os_name ($(uname -r))"
  cpu=$(awk -F': ' '/model name/{print $2; exit}' /proc/cpuinfo 2>/dev/null)
  mem=$(( $(awk '/MemTotal/{print $2}' /proc/meminfo 2>/dev/null || echo 0) / 1024 ))
  app=$(command -v rove-desktop 2>/dev/null || ls "$HOME"/Applications/Rove*.AppImage "$HOME"/Rove*.AppImage "$HOME"/Downloads/Rove*.AppImage 2>/dev/null | head -1)
  [ -z "$app" ] && [ -x /usr/bin/rove ] && app=/usr/bin/rove
  version=""
  command -v dpkg-query >/dev/null 2>&1 && version=$(dpkg-query -W -f='${Version}' rove 2>/dev/null)
  data="${XDG_DATA_HOME:-$HOME/.local/share}/wtf.rove.desktop"
  crashdir=""
  out_dir=$(xdg-user-dir DESKTOP 2>/dev/null || echo "$HOME/Desktop")
fi
[ -d "$out_dir" ] || out_dir="$HOME/Downloads"
[ -d "$out_dir" ] || out_dir="$HOME"
arch=$(uname -m)
disk=$(( $(df -k "$HOME" 2>/dev/null | awk 'NR==2{print $4}') / 1024 ))
running=0; pgrep -x Rove >/dev/null 2>&1 && running=1; pgrep -f rove-desktop >/dev/null 2>&1 && running=1
workers=$(pgrep -f rove-session-worker 2>/dev/null | wc -l | tr -d ' ')
cli=""; command -v rove >/dev/null 2>&1 && cli=$(rove --version 2>/dev/null | head -1)

# Rove's own files: names and sizes only, never their contents.
files=""
if [ -d "$data" ]; then
  for f in settings.json scripts.json games.json vault.bin; do
    [ -f "$data/$f" ] && files="$files$( [ -n "$files" ] && echo ,)$(jstr "$f"):$(wc -c < "$data/$f" | tr -d ' ')"
  done
fi

# Can this computer reach Rove and Roblox?
net=""
for u in https://play.rove.wtf https://149-28-67-232.sslip.io/health https://www.roblox.com https://apis.roblox.com https://clientsettingscdn.roblox.com/v2/client-version/MacPlayer; do
  r=$(curl -s -o /dev/null -m 8 -w '%{http_code} %{time_total}' "$u" 2>/dev/null)
  code=${r%% *}; t=${r#* }
  ms=$(awk -v t="$t" 'BEGIN{printf "%d", t*1000}')
  host=${u#https://}; host=${host%%/*}
  net="$net$( [ -n "$net" ] && echo ,){\"host\":$(jstr "$host"),\"status\":$(num "$code"),\"ms\":$(num "$ms")}"
done

# Rove's recent crash reports (macOS keeps them; the first part of each).
crashes=""
if [ -n "$crashdir" ] && [ -d "$crashdir" ]; then
  n=0
  for f in $(ls -t "$crashdir" 2>/dev/null | grep -iE '^(rove|Rove|rove-session-worker|rove-terminal)' | head -5); do
    when=$(date -r "$crashdir/$f" -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null)
    text=$(head -c 16000 "$crashdir/$f" 2>/dev/null)
    crashes="$crashes$( [ $n -gt 0 ] && echo ,){\"name\":$(jstr "$f"),\"time\":$(jstr "$when"),\"text\":$(jstr "$text")}"
    n=$((n+1))
  done
fi

file="$out_dir/rove-diagnostics-$stamp.json"
{
  printf '{"rove_diagnostics":1,"created":"%s","platform":"%s",' "$now" "$platform"
  printf '"os":%s,"arch":%s,"cpu":%s,"memory_mb":%s,"disk_free_mb":%s,' "$(jstr "$os_name")" "$(jstr "$arch")" "$(jstr "$cpu")" "$(num "$mem")" "$(num "$disk")"
  printf '"app":{"installed":%s,"version":%s,"running":%s,"workers_running":%s,"cli":%s},' "$(bool $([ -n "$app" ] && echo 1))" "$(jstr "$version")" "$(bool $running)" "$(num "$workers")" "$(jstr "$cli")"
  printf '"files":{%s},"network":[%s],"crashes":[%s]}\n' "$files" "$net" "$crashes"
} > "$file"

echo
echo "  Saved: ${file/#$HOME/~}"
echo "  Drop it on https://play.rove.wtf/report and the report fills itself in."
echo "  (It has no accounts, cookies or passwords in it. Open it to see everything it holds.)"
echo
if [ "$platform" = macos ]; then open -R "$file" 2>/dev/null; else (xdg-open "$out_dir" >/dev/null 2>&1 &); fi
