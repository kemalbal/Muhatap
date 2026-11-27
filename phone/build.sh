#!/bin/sh
# Phone side: CallWatcher.java + CallRecorder.java -> muhatap.dex (one dex, two entry classes).
# Tools are expected in ANDROID_ARAC (default: _arac/ at the repository root, not tracked by git):
#   jdk-17*/         Eclipse Temurin JDK 17
#   android.jar      from https://dl.google.com/android/repository/platform-36_r02.zip
#   d8.jar           from https://dl.google.com/android/repository/build-tools_r36_windows.zip (lib/d8.jar)
# The built muhatap.dex is committed; the Rust binary embeds it with include_bytes!.
set -e
cd "$(dirname "$0")"
TOOLS=${ANDROID_ARAC:-../_arac}
J=$(ls -d "$TOOLS"/jdk-17*)/bin
rm -rf classes out && mkdir classes out
"$J/javac" -source 17 -target 17 -encoding UTF-8 -nowarn -cp "$TOOLS/android.jar" -d classes CallWatcher.java CallRecorder.java
"$J/java" -cp "$TOOLS/d8.jar" com.android.tools.r8.D8 --release --min-api 31 --lib "$TOOLS/android.jar" \
    --output out $(find classes -name "*.class")
mv out/classes.dex muhatap.dex
rm -rf classes out
ls -la muhatap.dex
