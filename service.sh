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
LOG="$WCT_STATE_DIR/boot_restore.log"
# The log is appended to on every boot; keep it from growing without bound by
# trimming it to its last 200 lines once it passes 64 KiB.
if [ -f "$LOG" ] && [ "$(wc -c < "$LOG")" -gt 65536 ]; then
    tail -n 200 "$LOG" > "$LOG.tmp" && mv "$LOG.tmp" "$LOG"
fi

"$MODDIR/wct-backend" boot_restore >> "$LOG" 2>&1
