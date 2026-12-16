#!/system/bin/sh
# Root-manager/WebUI compatibility entry point. Backend actions live in Rust.
MODDIR=${0%/*}
[ "$MODDIR" = "$0" ] && MODDIR=.
BACKEND="${MODDIR}/wct-backend"

if [ ! -x "$BACKEND" ]; then
    printf '%s\n' '{"status":"error","message":"Rust backend binary is missing or not executable."}'
    exit 1
fi

exec "$BACKEND" "$@"
