#!/usr/bin/env bash
# Compile the auto-login JAR.
#
# Depends on the Apache Wave server JAR being present in ../dist/.
# Run apps/wave/fetch.sh first (or `pnpm --filter @darude/wave build`,
# which chains fetch + bridge build).
#
# The bridge JAR has to compile against Wave's own classes — Guice 3,
# Wave's ParticipantId/AccountStore/ServerRpcProvider, Typesafe Config.
# Wave's server JAR is a shaded fat jar that contains all of these, so
# pointing javac at the wave jar gets us the entire transitive set
# without any third-party download dance.
#
# Target JDK 8 for source AND bytecode: the JVM runtime is JDK 8 (see
# start.sh), and Wave's own classes are compiled at 1.7 / 1.8, so
# matching the floor avoids `UnsupportedClassVersionError` at load.

set -euo pipefail
cd "$(dirname "$0")"

WAVE_JAR_REL="../dist/wave-in-a-box-server-0.4.0-incubating.jar"
WAVE_JAR="$(cd "$(dirname "$WAVE_JAR_REL")" 2>/dev/null && pwd)/$(basename "$WAVE_JAR_REL")" || true
if [ ! -f "$WAVE_JAR" ]; then
  echo "bridge-java: $WAVE_JAR_REL not found." >&2
  echo "Run 'bash ../fetch.sh' (or 'pnpm --filter @darude/wave build') first." >&2
  exit 1
fi

# Prefer JDK 8 if installed (matches start.sh's runtime); fall back to
# whatever javac is on PATH and use --release 8.
if [ -x /usr/lib/jvm/java-8-openjdk-amd64/bin/javac ]; then
  JAVAC=/usr/lib/jvm/java-8-openjdk-amd64/bin/javac
  RELEASE_FLAGS=(-source 1.8 -target 1.8)
else
  JAVAC=javac
  # --release replaces -source/-target/-bootclasspath on JDK 9+; if
  # this javac is 8, --release 8 is invalid — try it and fall back.
  if $JAVAC --release 8 -version >/dev/null 2>&1; then
    RELEASE_FLAGS=(--release 8)
  else
    RELEASE_FLAGS=(-source 1.8 -target 1.8)
  fi
fi

rm -rf build dist
mkdir -p build dist

# Same JDK-8-preferred fallback as JAVAC above, used by both the
# extract below and the final jar packaging.
if [ -x /usr/lib/jvm/java-8-openjdk-amd64/bin/jar ]; then
  JAR=/usr/lib/jvm/java-8-openjdk-amd64/bin/jar
else
  JAR=jar
fi

# Wave's server JAR is a shaded fat jar that includes *both* .class
# and .java for some bundled Guava classes (GWT uses the .java files
# for client-side compilation). javac with that jar on -cp will
# happily try to compile those .java entries from source, and they
# reference @Nullable et al. that aren't on our classpath — 100+
# errors with no fix on our side. Workaround: extract .class files
# only into build/wave-classes/ and use that directory as the
# classpath instead.
mkdir -p build/wave-classes
( cd build/wave-classes && "$JAR" xf "$WAVE_JAR" )
find build/wave-classes -name '*.java' -delete

echo "bridge-java: compiling against $WAVE_JAR (class-only extract)"
find src/main/java -name '*.java' > sources.list
"$JAVAC" "${RELEASE_FLAGS[@]}" \
  -encoding UTF-8 \
  -cp build/wave-classes \
  -d build \
  @sources.list
rm -f sources.list
rm -rf build/wave-classes

"$JAR" cf dist/wave-darude-bridge.jar -C build .
rm -rf build

echo "bridge-java: built dist/wave-darude-bridge.jar"
