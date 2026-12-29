#!/system/bin/sh
# shellcheck disable=SC2034  # read by the root manager, not by this script
SKIPUNZIP=0

ui_print "━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
ui_print "  WiFi Config Tuner"
ui_print "  Generic Qualcomm Edition"
ui_print "━━━━━━━━━━━━━━━━━━━━━━━━━━━━"

# Device and patch detection, patch resolution, and stock-config import run
# inside Rust. This script remains the manager's installer hook and handles
# installer UI (ui_print / volume keys), which managers expose to shell.
# The ZIP carries one Rust binary per ABI. Keep whichever one runs on this
# device (64-bit first), install it as wct-backend and drop the rest.
WCT_SELECTED=
for abi in arm64-v8a armeabi-v7a; do
    candidate="$MODPATH/bin/$abi/wct-backend"
    [ -f "$candidate" ] || continue
    chmod 755 "$candidate"
    "$candidate" >/dev/null 2>&1
    rc=$?
    # 126/127 = could not execute (wrong architecture / missing loader);
    # anything else means the binary started (it prints usage and exits 1).
    if [ "$rc" -ne 126 ] && [ "$rc" -ne 127 ]; then
        WCT_SELECTED=$abi
        break
    fi
done
if [ -z "$WCT_SELECTED" ]; then
    ui_print "! ERROR: no compatible Rust backend in this ZIP for this device"
    ui_print "! (CPU ABI: $(getprop ro.product.cpu.abi 2>/dev/null))"
    exit 1
fi
cp "$MODPATH/bin/$WCT_SELECTED/wct-backend" "$MODPATH/wct-backend" || {
    ui_print "! ERROR: could not install the Rust backend."
    exit 1
}
chmod 755 "$MODPATH/wct-backend"
rm -rf "${MODPATH:?}/bin"
ui_print "- Backend : Rust ($WCT_SELECTED)"

PREPARE_OUTPUT=$("$MODPATH/wct-backend" prepare_install 2>/dev/null)
case "$PREPARE_OUTPUT" in
    '')
        ui_print "! ERROR: Rust installer produced no output."
        exit 1
        ;;
    '{"status":"error"'*)
        ui_print "! ERROR: $PREPARE_OUTPUT"
        exit 1
        ;;
esac
TAB=$(printf '\t')
IFS="$TAB" read -r DEVICE MODEL SOC PATCH_SOURCE PATCH_DIR CONFIG_SRC <<EOF
$PREPARE_OUTPUT
EOF

ui_print "- Device  : ${DEVICE:-unknown} (${MODEL:-unknown})"
ui_print "- Platform: ${SOC:-unknown}"
case "$PATCH_SOURCE" in
    device:*)       ui_print "- Patch   : Device-specific (${PATCH_SOURCE#device:}) ✓" ;;
    device-alias:*) ui_print "- Patch   : Device alias (${PATCH_SOURCE#device-alias:} for $DEVICE) ✓" ;;
    soc:*)          ui_print "- Patch   : SoC-level (${PATCH_SOURCE#soc:}) ✓" ;;
    generic_qcom)
        ui_print "- Patch   : Generic Qualcomm fallback"
        ui_print "  (No device/SoC-specific patch found)"
        ui_print "  Consider contributing a patch for: $DEVICE / $SOC"
        ;;
    *)
        ui_print "! ERROR: Rust installer returned an unknown patch source."
        exit 1
        ;;
esac

if [ -n "$CONFIG_SRC" ]; then
    case "$CONFIG_SRC" in
        /data/*) ui_print "- Config  : $CONFIG_SRC (edited in place) ✓" ;;
        *)
            ui_print "- Config  : Imported from $CONFIG_SRC ✓"
            ui_print "- Overlay : $MODPATH/system/${CONFIG_SRC#/}"
            ;;
    esac
else
    ui_print "! Warning : WCNSS_qcom_cfg.ini not found on this device."
    ui_print "! Tuning features will be unavailable until config is found."
fi

# ---------------------------------------------------------------------------
# Update detection: the saved profile lives outside the module directory.
# ---------------------------------------------------------------------------
SAVED_MODE=$(cat /data/adb/wcs/mode_status.txt 2>/dev/null)
case "$SAVED_MODE" in
    stock|balanced|perf|custom) ;;
    *) SAVED_MODE= ;;
esac

# During an update the old overlay is still mounted, so the config imported
# above may already be patched. Carry the old stock backup across.
OLD_MODULE=/data/adb/modules/wifi_config_tuner

# Remember which ROM the stock backup came from. If the ROM has changed, keep
# the old fingerprint (so this warning repeats) and say how to refresh it.
ROM_NOW=$(getprop ro.build.fingerprint)
ROM_OLD=$(cat "$OLD_MODULE/rom_fingerprint.txt" 2>/dev/null)
printf '%s\n' "${ROM_OLD:-$ROM_NOW}" > "$MODPATH/rom_fingerprint.txt"
if [ -n "$ROM_OLD" ] && [ "$ROM_OLD" != "$ROM_NOW" ]; then
    ui_print "! ROM changed since the stock config was saved."
    ui_print "! Remove this module, reboot, then install it again."
fi

if [ -n "$CONFIG_SRC" ] && [ "${CONFIG_SRC#/data/}" = "$CONFIG_SRC" ]; then
    OLD_BAK="$OLD_MODULE/system/${CONFIG_SRC#/}.bak"
    NEW_CFG="$MODPATH/system/${CONFIG_SRC#/}"
    if [ -s "$OLD_BAK" ]; then
        cp "$OLD_BAK" "$NEW_CFG.bak"
        # A saved profile is re-applied below, so start it from stock.
        case "$SAVED_MODE" in
            balanced|perf|custom) cp "$OLD_BAK" "$NEW_CFG" ;;
        esac
        chmod 644 "$NEW_CFG" "$NEW_CFG.bak"
    fi
fi

# A saved profile only counts during an update. If the old module is gone or
# marked for removal, this is a fresh install: forget the profile, or boot
# restore would bring it back. Snapshots are kept.
# (wifi_config_switcher is the module id used before v7.0.0.)
KEEP_PROFILE=0
for old in wifi_config_tuner wifi_config_switcher; do
    dir="/data/adb/modules/$old"
    [ -d "$dir" ] && [ ! -e "$dir/remove" ] && KEEP_PROFILE=1
done
if [ "$KEEP_PROFILE" = "0" ]; then
    rm -f /data/adb/wcs/mode_status.txt /data/adb/wcs/custom.patch
    SAVED_MODE=
fi

# ---------------------------------------------------------------------------
# 4. Permissions
# ---------------------------------------------------------------------------
chmod +x "$MODPATH/wct-backend"

# ---------------------------------------------------------------------------
# 5. Optional: pick an initial profile with the Volume buttons
#    Volume Down = cycle, Volume Up = confirm. Auto-continues at Stock after
#    ~15s of no input so a headless flash (fastboot/ADB sideload, or a
#    manager app that doesn't forward /dev/input to this shell) never hangs.
# ---------------------------------------------------------------------------
CAN_PROMPT=1
command -v getevent >/dev/null 2>&1 || CAN_PROMPT=0
# Toybox on some ROMs has no `timeout`; fall back to the root manager's busybox.
TIMEOUT_CMD=""
if command -v timeout >/dev/null 2>&1; then
    TIMEOUT_CMD="timeout"
else
    for BB in /data/adb/magisk/busybox /data/adb/ksu/bin/busybox /data/adb/ap/bin/busybox; do
        if [ -x "$BB" ] && "$BB" timeout 1 true >/dev/null 2>&1; then
            TIMEOUT_CMD="$BB timeout"
            break
        fi
    done
fi
[ -n "$TIMEOUT_CMD" ] || CAN_PROMPT=0
ls /dev/input/event* >/dev/null 2>&1 || CAN_PROMPT=0

if [ -n "$SAVED_MODE" ]; then
    ui_print "- Previous profile found: $SAVED_MODE (skipping selection)"
    if [ "$SAVED_MODE" != "stock" ]; then
        if "$MODPATH/wct-backend" boot_restore >/dev/null 2>&1; then
            ui_print "  Re-applied"
        else
            ui_print "! Could not re-apply it now; check the app after reboot"
        fi
    fi
elif [ "$CAN_PROMPT" = "1" ] && [ -f "$PATCH_DIR/perf.patch" ] && [ -f "$PATCH_DIR/balanced.patch" ]; then
    ui_print " "
    ui_print "- Select an initial profile:"
    ui_print "  Volume Down = next option, Volume Up = confirm"
    ui_print "  (leaves at Stock automatically after 15s of no input)"

    PROFILES="stock balanced perf"
    cp_label() {
        # $1 = index into PROFILES (0/1/2)
        cpl_i=0
        for cpl_p in $PROFILES; do
            if [ "$cpl_i" -eq "$1" ]; then
                case "$cpl_p" in
                    stock)    echo "Stock (no changes)" ;;
                    balanced) echo "Balanced" ;;
                    perf)     echo "Performance" ;;
                esac
                return
            fi
            cpl_i=$((cpl_i + 1))
        done
    }
    cp_value() {
        cpv_i=0
        for cpv_p in $PROFILES; do
            [ "$cpv_i" -eq "$1" ] && echo "$cpv_p" && return
            cpv_i=$((cpv_i + 1))
        done
    }

    SEL=1  # start on Balanced — a safe, useful default
    LAST_PRINTED=""
    ELAPSED=0
    MAXWAIT=15
    CHOSEN=""

    while [ "$ELAPSED" -lt "$MAXWAIT" ]; do
        CUR_LABEL=$(cp_label "$SEL")
        if [ "$CUR_LABEL" != "$LAST_PRINTED" ]; then
            ui_print "  > ${CUR_LABEL}"
            LAST_PRINTED="$CUR_LABEL"
        fi

        # shellcheck disable=SC2086  # TIMEOUT_CMD is deliberately word-split
        LINE=$($TIMEOUT_CMD 1 getevent -lc 1 2>/dev/null | grep -m1 "KEY_VOLUME")
        ELAPSED=$((ELAPSED + 1))
        [ -z "$LINE" ] && continue

        # getevent -l format: "<device>: EV_KEY  KEY_VOLUMEUP/DOWN  DOWN/UP/REPEAT"
        # Fields, not substring match — "KEY_VOLUMEDOWN" itself contains "DOWN".
        KEYNAME=$(printf '%s' "$LINE" | awk '{print $(NF-1)}')
        STATE=$(printf '%s' "$LINE" | awk '{print $NF}')
        [ "$STATE" != "DOWN" ] && continue

        case "$KEYNAME" in
            KEY_VOLUMEDOWN)
                SEL=$(( (SEL + 1) % 3 ))
                ELAPSED=0
                ;;
            KEY_VOLUMEUP)
                CHOSEN=$(cp_value "$SEL")
                break
                ;;
        esac
    done

    if [ -z "$CHOSEN" ]; then
        ui_print "  (no input — leaving at Stock; pick a profile anytime in the app)"
    elif [ "$CHOSEN" = "stock" ]; then
        ui_print "- Profile: Stock (no changes applied)"
    else
        ui_print "- Applying ${CHOSEN} profile..."
        if "$MODPATH/wct-backend" apply_mode "$CHOSEN" >/dev/null 2>&1; then
            ui_print "  Done — change anytime from the app"
        else
            ui_print "! Could not apply ${CHOSEN} now; check the app after reboot"
        fi
    fi
else
    ui_print "- Profile selection needs button input, which isn't available"
    ui_print "  here (headless flash) — pick a profile anytime from the app"
fi

# Reflect the active profile (whatever it ended up being) on the module
# card in KernelSU/Magisk Manager, so it's visible without opening the WebUI.
"$MODPATH/wct-backend" sync_description >/dev/null 2>&1

ui_print "━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
ui_print "  Installation complete!"
ui_print "  Patch: $PATCH_SOURCE"
ui_print "━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
