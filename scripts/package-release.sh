#!/usr/bin/env bash
# Package the two CI binaries on the Linux release runner. Keep dist intact for RPMs.
set -euo pipefail
input=${1:?input directory required}
output=${2:?new output directory required}
mkdir "$output"
for platform in linux-x86_64 windows-x86_64; do
  ext=
  if [[ $platform == windows-* ]]; then ext=.exe; fi
  binary="$input/sdm-$platform$ext"
  staged="$output/sdm$ext"
  archive="$output/sdm-$platform.zip"
  test -s "$binary"
  install -m 755 "$binary" "$staged"
  zip -9 -X -j "$archive" "$staged"
  unzip -p "$archive" "sdm$ext" | cmp - "$binary"
  unlink "$staged"
done
