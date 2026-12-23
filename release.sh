#!/usr/bin/env bash
# Build the beta bundles and collect what a tester needs into dist/<version>/.
#
#   ./release.sh                     build quietly, then collect the artifacts
#   ./release.sh -v                  the same, streaming the build output
#   TARGET_GLIBC=2.39 ./release.sh   refuse to ship when an artifact needs a newer glibc
#
# The version lives in three files and this script refuses to build when they disagree: the bundle
# names come from tauri.conf.json while the window shows the crate version, so a mismatch ships a
# build that cannot say which build it is.
set -euo pipefail
cd "$(dirname "$0")"

verbose=0
for arg in "$@"; do
  case "$arg" in
    -v | --verbose) verbose=1 ;;
    -h | --help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *)
      echo "release.sh: unknown option ${arg} (try --help)" >&2
      exit 2
      ;;
  esac
done

log="${TMPDIR:-/tmp}/ambientweaver-release.log"

# --- one version, three files ----------------------------------------------------------------
tauri_version="$(node -p "require('./src-tauri/tauri.conf.json').version")"
package_version="$(node -p "require('./package.json').version")"
cargo_version="$(awk '/^\[workspace\.package\]/{f=1;next} /^\[/{f=0} f && /^version *=/{gsub(/[",]/,"",$3); print $3; exit}' Cargo.toml)"

if [ "$tauri_version" != "$package_version" ] || [ "$tauri_version" != "$cargo_version" ]; then
  echo "release.sh: the three version fields disagree — bump them together" >&2
  echo "  src-tauri/tauri.conf.json        $tauri_version   (names the bundles)" >&2
  echo "  package.json                     $package_version" >&2
  echo "  Cargo.toml [workspace.package]   $cargo_version   (what the window shows)" >&2
  exit 1
fi
# The README quotes the version in its status line and its install commands, and stale docs are the
# one thing this repo keeps fixing. Not fatal (a doc is not an artifact), but loud.
readme_version="$(grep -oE 'ambientWeaver_[0-9]+\.[0-9]+\.[0-9]+' README.md | head -1 | sed 's/^ambientWeaver_//')"
if [ "$readme_version" != "$tauri_version" ]; then
  echo "release.sh: README.md still says ${readme_version:-nothing} — update its status line and" >&2
  echo "  install commands to ${tauri_version}" >&2
fi

version="$tauri_version"
# The collector clears `dist/<version>/` with `rm -rf`; an empty version would take the whole dist
# folder — every earlier artifact — with it.
[ -n "$version" ] || {
  echo "release.sh: no version found to collect into" >&2
  exit 1
}

# --- build -----------------------------------------------------------------------------------
build() {
  # Bundles every target tauri.conf.json asks for, then the bridge: Tauri only packages the app,
  # and an agent that speaks stdio needs `ambientweaver-mcp` next to it.
  #
  # Clear the old bundles first: Tauri leaves the previous version's files behind, and a glob that
  # picks them up would ship two versions (and two builds) under one folder.
  rm -rf target/release/bundle
  npm run tauri build
  cargo build --release -p ambientweaver-mcp --bin ambientweaver-mcp
}

echo "building ambientWeaver ${version}…"
if [ "$verbose" = 1 ]; then
  build
elif ! build >>"$log" 2>&1; then
  echo "build failed — last lines of $log:" >&2
  tail -n 25 "$log" >&2
  exit 1
fi

shopt -s nullglob
artifacts=(
  target/release/bundle/appimage/*.AppImage
  target/release/bundle/deb/*.deb
  target/release/bundle/rpm/*.rpm
)
shopt -u nullglob

if [ ${#artifacts[@]} -eq 0 ]; then
  echo "release.sh: no bundles in target/release/bundle — check the bundling step" >&2
  exit 1
fi

# Belt and braces: every artifact must be the version this run just built.
for artifact in "${artifacts[@]}"; do
  case "${artifact##*/}" in
    *"${version}"*) ;;
    *)
      echo "release.sh: ${artifact} is not version ${version} — remove target/release/bundle" >&2
      exit 1
      ;;
  esac
done

out="dist/${version}"
rm -rf "$out"
mkdir -p "$out"
cp "${artifacts[@]}" target/release/ambientweaver-mcp "$out/"

# --- what each artifact actually needs --------------------------------------------------------
# The highest GLIBC_2.x symbol version a binary cannot start without.
glibc_floor() {
  readelf -V "$1" 2>/dev/null |
    awk '/\.gnu\.version_r/,/\.gnu\.version_d/' |
    grep -o 'GLIBC_2\.[0-9]*' |
    sort -uV |
    tail -1
}

# The AppImage's real floor is set by the GTK/WebKit it bundles, not by our own binary.
appimage_floor() {
  local image=$1 offset work lib
  command -v unsquashfs >/dev/null || return 0
  offset="$("$image" --appimage-offset 2>/dev/null)" || return 0
  work="$(mktemp -d)"
  unsquashfs -o "$offset" -d "$work" -q "$image" "usr/lib/libwebkit2gtk-4.1.so.0" >/dev/null 2>&1 || true
  lib="$(find "$work" -name 'libwebkit2gtk-4.1.so.0*' -print -quit)"
  [ -n "$lib" ] && glibc_floor "$lib"
  rm -rf "$work"
}

too_new() { # required > allowed
  [ -n "$1" ] && [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -1)" = "$2" ]
}

app_floor="$(glibc_floor target/release/ambientweaver)"
bridge_floor="$(glibc_floor target/release/ambientweaver-mcp)"
image_floor=""
for artifact in "${artifacts[@]}"; do
  case "$artifact" in *.AppImage) image_floor="$(appimage_floor "$artifact")" ;; esac
done

if [ -n "${TARGET_GLIBC:-}" ]; then
  allowed="GLIBC_${TARGET_GLIBC#GLIBC_}"
  for pair in "app:${app_floor}" "bridge:${bridge_floor}" "AppImage:${image_floor}"; do
    if too_new "${pair#*:}" "$allowed"; then
      echo "release.sh: the ${pair%%:*} needs ${pair#*:} but TARGET_GLIBC allows only ${allowed}" >&2
      echo "  build on an older distro (or in a container) instead of shipping this" >&2
      exit 1
    fi
  done
fi

# --- checksums, receipt, instructions --------------------------------------------------------
shipped=()
for artifact in "${artifacts[@]}"; do
  shipped+=("$out/${artifact##*/}")
done
shipped+=("$out/ambientweaver-mcp")
# The licence travels with the binaries: the bundles claim MIT.
cp LICENSE "$out/LICENSE"
shipped+=("$out/LICENSE")
( cd "$out" && sha256sum "${shipped[@]##*/}" >SHA256SUMS.txt )

commit="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
if ! git diff --quiet 2>/dev/null || ! git diff --cached --quiet 2>/dev/null; then
  commit="${commit} (uncommitted changes)"
fi

cat >"$out/RELEASE.txt" <<EOF
ambientWeaver ${version}
built        $(date -u '+%Y-%m-%d %H:%M UTC')
commit       ${commit}
host         $(. /etc/os-release && echo "${PRETTY_NAME}") · $(ldd --version | head -1 | awk '{print $NF}')
toolchain    $(rustc --version) · node $(node --version)
glibc floor  app ${app_floor}, bridge ${bridge_floor}, AppImage ${image_floor:-unknown (bundled GTK/WebKit)}
audio        needs PipeWire, PulseAudio or ALSA; nothing is bundled for that
EOF

echo
echo "ambientWeaver ${version} → ${out}/"
for file in "${shipped[@]}"; do
  printf '  %6s  %s\n' "$(LC_ALL=C du -h "$file" | cut -f1)" "${file##*/}"
done
echo "  $(wc -l <"$out/SHA256SUMS.txt") checksums in SHA256SUMS.txt, receipt in RELEASE.txt"

echo
echo "Send the whole folder — or one archive: tar -C dist -czf ambientweaver-${version}.tar.gz ${version}"
echo "Tester commands:"
for file in "${shipped[@]}"; do
  case "$file" in
    *.AppImage)
      echo "  Arch family  chmod +x ${file##*/} && ./${file##*/}   # self-contained; needs fuse2 or --appimage-extract-and-run"
      ;;
    *.deb) echo "  Debian/Ubuntu  sudo apt install ./${file##*/}   # pulls webkit2gtk-4.1 + gtk3" ;;
    *.rpm) echo "  Fedora         sudo dnf install ./${file##*/}" ;;
    *ambientweaver-mcp) echo "  Agent bridge   ${file##*/} — stdio⇄socket, needs the app running" ;;
  esac
done
echo
echo "Compatibility: the app and bridge need glibc ${app_floor#GLIBC_}; the AppImage also ships"
echo "GTK/WebKit built on this machine (${image_floor:-unknown}), so it only starts on a distro at"
echo "least as new as this one — build that artifact in a container for older testers."
echo "The window shows its version next to the title: ask for it in every bug report."
