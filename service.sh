#!/system/bin/sh
# Root-manager boot hook. Saved-profile restoration is implemented in Rust.
MODDIR=${0%/*}
[ "$MODDIR" = "$0" ] && MODDIR=.
WCS_STATE_DIR="/data/adb/wcs"

mkdir -p "$WCS_STATE_DIR"
chmod +x "$MODDIR/backend.sh" "$MODDIR/wct-backend"
"$MODDIR/wct-backend" boot_restore >> "$WCS_STATE_DIR/boot_restore.log" 2>&1
