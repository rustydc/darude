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
