#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    echo "usage: package-release.sh <wct-backend> <output-zip>" >&2
    exit 2
fi

BACKEND=$1
OUTPUT=$2
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
TEMP_ROOT=$(mktemp -d)
trap 'rm -rf "$TEMP_ROOT"' EXIT HUP INT TERM
STAGE="$TEMP_ROOT/module"

if [ ! -f "$BACKEND" ]; then
    echo "Android backend binary not found: $BACKEND" >&2
    exit 1
fi
for file in module.prop update.json customize.sh service.sh backend.sh chip_map.tsv device_aliases.txt banner.png webroot/index.html; do
    if [ ! -f "$ROOT/$file" ]; then
        echo "Required module file not found: $file" >&2
        exit 1
    fi
done

mkdir -p "$STAGE/webroot"
for file in module.prop update.json customize.sh service.sh backend.sh chip_map.tsv device_aliases.txt banner.png; do
    cp "$ROOT/$file" "$STAGE/$file"
done
cp "$ROOT/webroot/index.html" "$STAGE/webroot/index.html"
cp "$BACKEND" "$STAGE/wct-backend"
chmod 755 "$STAGE/wct-backend"

for patch_dir in devices soc generic_qcom; do
    source_dir="$ROOT/patches/$patch_dir"
    [ -d "$source_dir" ] || continue
    find "$source_dir" -type f -name '*.patch' -print | while IFS= read -r patch; do
        relative=${patch#"$ROOT/patches/"}
        destination="$STAGE/patches/$relative"
        mkdir -p "$(dirname "$destination")"
        cp "$patch" "$destination"
    done
done

if [ -d "$STAGE/patches/generic_qcom" ] &&
    { [ ! -f "$STAGE/patches/generic_qcom/perf.patch" ] ||
      [ ! -f "$STAGE/patches/generic_qcom/balanced.patch" ]; }; then
    echo "Incomplete patch profile: patches/generic_qcom" >&2
    exit 1
fi

find "$STAGE/patches" -mindepth 2 -type d -print 2>/dev/null | while IFS= read -r profile_dir; do
    if [ ! -f "$profile_dir/perf.patch" ] || [ ! -f "$profile_dir/balanced.patch" ]; then
        echo "Incomplete patch profile: ${profile_dir#"$STAGE/"}" >&2
        exit 1
    fi
done

mkdir -p "$(dirname "$OUTPUT")"
OUTPUT=$(CDPATH= cd -- "$(dirname -- "$OUTPUT")" && pwd)/$(basename -- "$OUTPUT")
rm -f "$OUTPUT"
(cd "$STAGE" && zip -qr "$OUTPUT" .)
unzip -tq "$OUTPUT"
echo "Created $OUTPUT"
