#!/usr/bin/env bash
# Build an installable APK with stock JDK + Android SDK tools. No Gradle,
# downloaded libraries, Play Services or API keys required.
set -euo pipefail
cd "$(dirname "$0")"
sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
platform=${ANDROID_JAR:-$sdk/platforms/android-35/android.jar}
bt=${BUILD_TOOLS:-$sdk/build-tools/35.0.0}
java=${JAVA_HOME:+$JAVA_HOME/bin/}
src=app/src/main
if [[ ! -f "$platform" || ! -x "$bt/aapt2" ]]; then
    echo "Set ANDROID_HOME and install platforms;android-35 and build-tools;35.0.0" >&2
    exit 1
fi
mkdir -p build
tmp=$(mktemp -d build/tmp.XXXXXXXX)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/gen" "$tmp/classes"
"$bt/aapt2" compile --dir "$src/res" -o "$tmp/res.zip"
"$bt/aapt2" link -I "$platform" -o "$tmp/unsigned.apk" --manifest "$src/AndroidManifest.xml" \
    --java "$tmp/gen" "$tmp/res.zip"
"$bt/aidl" --lang=java --min_sdk_version=26 -I"$src/aidl" \
    -p"$(dirname "$platform")/framework.aidl" -o"$tmp/gen" "$src"/aidl/android/support/customtabs/*.aidl
"${java}javac" -encoding UTF-8 -source 8 -target 8 -Xlint:-options -bootclasspath "$platform:$bt/core-lambda-stubs.jar" \
    -d "$tmp/classes" "$src"/java/io/darude/shelves/*.java "$tmp"/gen/io/darude/shelves/R.java \
    "$tmp"/gen/android/support/customtabs/*.java
"$bt/d8" --release --lib "$platform" --min-api 26 --output "$tmp" \
    "$tmp"/classes/io/darude/shelves/*.class "$tmp"/classes/android/support/customtabs/*.class
zip -qj "$tmp/unsigned.apk" "$tmp/classes.dex"
"$bt/zipalign" -f -p 4 "$tmp/unsigned.apk" "$tmp/aligned.apk"
key=${DARUDE_KEYSTORE:-$HOME/.android/darude-shelves-debug.jks}
if [[ -z "${DARUDE_KEYSTORE:-}" ]]; then
    export DARUDE_KEY_PASSWORD=android
    if [[ ! -f "$key" ]]; then
        mkdir -p "$(dirname "$key")"
        "${java}keytool" -genkeypair -keystore "$key" -storepass android -keypass android \
            -alias debug -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Android Debug"
    fi
fi
apk=build/darude-shelves.apk
"$bt/apksigner" sign --ks "$key" --ks-pass env:DARUDE_KEY_PASSWORD --out "$apk" "$tmp/aligned.apk"
"$bt/apksigner" verify --verbose "$apk"
# Extract the certificate of the actual signed APK, independent of key alias.
digest=$("$bt/apksigner" verify --print-certs "$apk" | awk '/^Signer #1 certificate SHA-256 digest:/ {print $NF}')
[[ "$digest" =~ ^[A-Fa-f0-9]{64}$ ]] || { echo "Missing signing certificate" >&2; exit 1; }
printf '%s\n' "$digest" | tr '[:lower:]' '[:upper:]' | sed 's/../&:/g; s/:$//' > build/certificate.txt
echo "Built android/$apk"
echo "Darude Shelves signing certificate (SHA-256)"
cat build/certificate.txt
