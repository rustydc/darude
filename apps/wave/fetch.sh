#!/usr/bin/env bash
# Downloads the Apache Wave 0.4.0-incubating binary distribution from
# the Apache archive into this app dir, then patches the GWT webclient
# bundle for modern browsers (see polyfill block at the bottom).
#
# Idempotent on both halves: skips the download if dist/ + war/ are
# already populated, and skips the patch if the marker is present.

set -euo pipefail
cd "$(dirname "$0")"

if [ ! -f dist/wave-in-a-box-server-0.4.0-incubating.jar ] || [ ! -d war/webclient ]; then
  URL="https://archive.apache.org/dist/incubator/wave/0.4.0-incubating/apache-wave-bin-0.4.0-incubating.tar.bz2"
  TMP=$(mktemp -d)
  trap "rm -rf $TMP" EXIT

  echo "wave: downloading bundle (~33MB) from archive.apache.org..."
  curl -sL -o "$TMP/wave.tar.bz2" "$URL"
  echo "wave: extracting..."
  tar -xjf "$TMP/wave.tar.bz2" -C "$TMP"
  SRC="$TMP/apache-wave-bin-0.4.0-incubating"

  # Vendor only what we need to run the server. Skip Windows scripts,
  # import/export tools, etc.
  mkdir -p dist war
  cp "$SRC/dist/wave-in-a-box-server-0.4.0-incubating.jar" dist/
  cp -r "$SRC/war/." war/
  echo "wave: bundle installed (server jar + web client assets)"
else
  echo "wave: bundle already present, skipping download"
fi

# Patch the GWT webclient bundle with a keyIdentifier polyfill.
#
# Wave 0.4 reads event.keyIdentifier on every keystroke; modern
# Chrome / Firefox removed that deprecated KeyboardEvent property
# (a non-standard alias for .key from the DOM Level 3 draft). When
# undefined comes back, Wave's editor uses it as a StringMap key,
# StringMap rejects null/undefined keys, and the whole edit pipeline
# blows up with 'StringMap/StringSet cannot contain null keys'.
#
# Polyfill prepended to the .cache.js (one per GWT permutation; we
# patch all of them). Format follows the old DOM3 keyIdentifier
# spec: 'U+XXXX' for printable characters, named tokens like 'Left'
# for arrows etc. — enough for Wave's switch statements. Idempotent
# via the marker comment.
for f in war/webclient/*.cache.js; do
  if grep -q "darude-keyidentifier-polyfill" "$f"; then
    continue
  fi
  cat <<'EOF' > "$f.patched"
/* darude-keyidentifier-polyfill */
(function(){
  if (typeof KeyboardEvent === 'undefined') return;
  if ('keyIdentifier' in KeyboardEvent.prototype) return;
  var named = {
    'ArrowLeft':'Left', 'ArrowRight':'Right', 'ArrowUp':'Up', 'ArrowDown':'Down',
    'Enter':'Enter', 'Escape':'U+001B', 'Tab':'U+0009',
    'Backspace':'U+0008', 'Delete':'U+007F',
    'Home':'Home', 'End':'End', 'PageUp':'PageUp', 'PageDown':'PageDown',
    ' ':'U+0020'
  };
  Object.defineProperty(KeyboardEvent.prototype, 'keyIdentifier', {
    configurable: true,
    get: function(){
      var k = this.key;
      if (!k) return '';
      if (named.hasOwnProperty(k)) return named[k];
      if (k.length === 1) {
        var hex = k.charCodeAt(0).toString(16).toUpperCase();
        while (hex.length < 4) hex = '0' + hex;
        return 'U+' + hex;
      }
      return k;
    }
  });
})();
EOF
  cat "$f" >> "$f.patched"
  mv "$f.patched" "$f"
  echo "wave: patched $(basename "$f") with keyIdentifier polyfill"
done

# Darude branding: a more nostalgic Google Wave look. Two asset swaps in
# war/ plus two compiled-host-page edits in the server jar. As with the
# polyfill above, no Wave *source* is touched — we re-skin the fetched
# artifacts at build time, idempotently.
#
#   - favicon.ico  -> war/static/favicon.ico   (browser-tab icon; the
#                     host pages link /static/favicon.ico)
#   - logo.gif     -> war/static/logo.gif       (the "Google wave"
#                     wordmark; TopBar's <img> is repointed here)
#
# The browser-tab <title>, the topbar logo path/size, and the topbar
# text live in GXP templates compiled into the shaded server jar
# (org/waveprotocol/box/server/gxp/*.class), so branding/patch_class.py
# rewrites those Utf8 constants in place. All edits are idempotent.
cp branding/favicon.ico war/static/favicon.ico
cp branding/logo.gif    war/static/logo.gif
echo "wave: installed Google Wave favicon + topbar logo"

JAR="dist/wave-in-a-box-server-0.4.0-incubating.jar"
GXP="org/waveprotocol/box/server/gxp"
JAR_ABS="$(pwd)/$JAR"
WORK="$(mktemp -d)"
unzip -oq "$JAR" "$GXP/WaveClientPage.class" "$GXP/TopBar.class" -d "$WORK"

# Browser-tab title: "Wave in a Box" -> "Google Wave".
wcp=$(python3 branding/patch_class.py "$WORK/$GXP/WaveClientPage.class" \
  '<title>Wave in a Box</title>' '<title>Google Wave</title>')
# Topbar: repoint the logo <img> to the (animated) wordmark and bound its
# height to the 32px bar; drop the now-redundant "Wave in a box" caption
# (the wordmark already reads "Google wave").
tb=$(python3 branding/patch_class.py "$WORK/$GXP/TopBar.class" \
  'src="/static/logo.png" alt="logo" class="logo"' 'src="/static/logo.gif" alt="logo" class="logo" height="28"' \
  '<div class="title">Wave in a box</div>' '<div class="title"></div>')

if [ "$wcp" = CHANGED ] || [ "$tb" = CHANGED ]; then
  ( cd "$WORK" && jar uf "$JAR_ABS" "$GXP/WaveClientPage.class" "$GXP/TopBar.class" )
  echo "wave: patched host page (Google Wave title + topbar)"
else
  echo "wave: host-page branding already applied"
fi
rm -rf "$WORK"

# ---------------------------------------------------------------------------
# Build the auto-login bridge JAR (compiles against the shaded Wave server
# JAR; needs a JDK 8 javac — see bridge-java/build.sh) and the Rust capnp
# sidecar (wave.v1), then pack the self-contained OCI image the manifest
# points at (runtime: image, archive: img.tar). Daemonless, from host
# artifacts; no host /usr or /etc is bound.
SCRIPT_DIR="$PWD"  # fetch.sh cd'd into apps/wave at the top
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

echo "wave: building auto-login bridge JAR..."
bash "$SCRIPT_DIR/bridge-java/build.sh"

echo "wave: building wave-bridge (capnp sidecar)..."
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-wave-bridge )

# The image bundles the whole JDK 8 JRE at its real absolute path
# (/usr/lib/jvm/java-8-openjdk-amd64/jre) plus the bits it dereferences out of
# the tree: /etc/java-8-openjdk (jvm-amd64.cfg + java.security et al., which
# jre/lib/{amd64/jvm.cfg,security/*} symlink to) and the Java cacerts
# truststore (jre/lib/security/cacerts -> /etc/ssl/certs/java/cacerts). The
# `cp -a` in the packer preserves those internal symlinks, so they resolve
# in-image once their targets are present.
JVM=/usr/lib/jvm/java-8-openjdk-amd64

# AWT's font stack dlopen()s libfontconfig.so.1 at runtime (fontpath.c), so
# it never appears in any ldd closure — and without it (plus fontconfig's
# config and at least one real font, staged below) the first AWT text call
# (the /iniavatars initials servlet) dies with the classic
# sun.awt.FontConfiguration.getVersion NullPointerException.
FC_LIB="$(ldconfig -p | awk '/libfontconfig\.so\.1 \(/{print $NF; exit}')"
if [ -z "$FC_LIB" ]; then
  echo "wave: libfontconfig.so.1 not found on host — install fontconfig (scripts/setup-ubuntu.sh)" >&2
  exit 1
fi

# The JVM's native libraries (libjvm.so, libawt, libfontmanager, …) pull a
# system-lib closure that lives OUTSIDE the JVM tree — libstdc++, libgcc_s,
# libm, libz, and the AWT/font/X11 chain. busybox is static and bash only
# pulls libc+ld, so none of these come for free. Walk ldd over the launcher
# and every JRE .so (plus the dlopen'd libfontconfig), collect the absolute
# lib paths outside the JVM tree, and stage each at its ldd-reported path
# with the real (dereferenced) bytes — a from-scratch rootfs has no
# /lib->usr merge symlink, so the loader needs the bytes at the exact path
# it searches.
LIB_ADDS=( --add "$(readlink -f "$FC_LIB"):$FC_LIB" )
while read -r p; do
  [ -e "$p" ] || continue
  case "$p" in "$JVM"/*) continue ;; esac   # already inside the bundled JRE
  LIB_ADDS+=( --add "$(readlink -f "$p"):$p" )
done < <(
  { ldd "$JVM/jre/bin/java"
    ldd "$FC_LIB"
    find "$JVM/jre/lib" -name '*.so*' -type f -print0 | xargs -0 -r -n1 ldd
  } 2>/dev/null | grep -oE '/[A-Za-z0-9_./+-]+\.so[0-9.]*' | sort -u
)

bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "$(command -v bash):/bin/bash" \
  --add "$JVM/jre:$JVM/jre" \
  --add "/etc/java-8-openjdk:/etc/java-8-openjdk" \
  --add "/etc/ssl/certs/java/cacerts:/etc/ssl/certs/java/cacerts" \
  --add "/etc/fonts:/etc/fonts" \
  --add "/usr/share/fontconfig:/usr/share/fontconfig" \
  --add "/usr/share/fonts/truetype/dejavu:/usr/share/fonts/truetype/dejavu" \
  "${LIB_ADDS[@]}" \
  --bin "$REPO_ROOT/platformd-rs/target/release/wave-bridge:/app/bin/wave-bridge" \
  --add "dist/wave-in-a-box-server-0.4.0-incubating.jar:/app/dist/wave-in-a-box-server-0.4.0-incubating.jar" \
  --add "bridge-java/dist/wave-darude-bridge.jar:/app/bridge-java/dist/wave-darude-bridge.jar" \
  --add "war:/app/war" \
  --add "server.config:/app/server.config" \
  --add "wiab-logging.conf:/app/wiab-logging.conf" \
  --add "jaas.config:/app/jaas.config" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/wave" \
  --out "img.tar" >/dev/null
echo "wave: packed img.tar (runtime: image)"
