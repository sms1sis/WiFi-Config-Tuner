#!/system/bin/sh
# Root-manager boot hook. Saved-profile restoration is implemented in Rust.
MODDIR=${0%/*}
[ "$MODDIR" = "$0" ] && MODDIR=.
# Same variables (and default) the Rust backend reads; exported so both agree.
WCT_MODDIR="$MODDIR"
WCT_STATE_DIR="${WCT_STATE_DIR:-/data/adb/wcs}"
export WCT_MODDIR WCT_STATE_DIR

mkdir -p "$WCT_STATE_DIR"
chmod +x "$MODDIR/backend.sh" "$MODDIR/wct-backend"
"$MODDIR/wct-backend" boot_restore >> "$WCT_STATE_DIR/boot_restore.log" 2>&1
