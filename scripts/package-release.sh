#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    echo "usage: package-release.sh <arm64-wct-backend> <armv7-wct-backend> <output-zip>" >&2
    exit 2
fi

BACKEND_ARM64=$1
BACKEND_ARM=$2
OUTPUT=$3
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
TEMP_ROOT=$(mktemp -d)
trap 'rm -rf "$TEMP_ROOT"' EXIT HUP INT TERM
STAGE="$TEMP_ROOT/module"

# ELF e_machine (byte at offset 18): 0xb7 = AArch64, 0x28 = ARM. Guards against
# the two binaries being passed in the wrong order.
check_elf() {
    file=$1
    expected=$2
    label=$3
    if [ ! -f "$file" ]; then
        echo "Android backend binary not found: $file" >&2
        exit 1
    fi
    magic=$(od -An -tx1 -N4 "$file" | tr -d ' \n')
    machine=$(od -An -tx1 -j18 -N1 "$file" | tr -d ' \n')
    if [ "$magic" != "7f454c46" ] || [ "$machine" != "$expected" ]; then
        echo "$file is not a $label ELF executable" >&2
        exit 1
    fi
}
check_elf "$BACKEND_ARM64" b7 "64-bit ARM (arm64-v8a)"
check_elf "$BACKEND_ARM" 28 "32-bit ARM (armeabi-v7a)"
for file in module.prop update.json customize.sh service.sh backend.sh chip_map.tsv device_aliases.txt banner.png webroot/index.html webroot/fonts/inter-latin-400-normal.woff2; do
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
cp -R "$ROOT/webroot/fonts" "$STAGE/webroot/fonts"
# One binary per ABI; customize.sh keeps the one that runs on the device and
# moves it to the module root as wct-backend.
mkdir -p "$STAGE/bin/arm64-v8a" "$STAGE/bin/armeabi-v7a"
cp "$BACKEND_ARM64" "$STAGE/bin/arm64-v8a/wct-backend"
cp "$BACKEND_ARM" "$STAGE/bin/armeabi-v7a/wct-backend"
chmod 755 "$STAGE"/bin/*/wct-backend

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
OUTPUT=$(CDPATH='' cd -- "$(dirname -- "$OUTPUT")" && pwd)/$(basename -- "$OUTPUT")
rm -f "$OUTPUT"
(cd "$STAGE" && zip -qr "$OUTPUT" .)
unzip -tq "$OUTPUT"
echo "Created $OUTPUT"
