#!/system/bin/sh
# backend.sh - WiFi Config Tuner Backend (Generic Qualcomm Edition)
# Patch-based architecture: reads perf.patch / balanced.patch instead of hardcoded params
export PATH=/data/adb/ap/bin:/data/adb/ksu/bin:/system/bin:/system/xbin:/vendor/bin

MODDIR=${0%/*}
WLAN_DEV="wlan0"
WLAN_SYS="/sys/class/net/${WLAN_DEV}"

# Persistent state directory — survives module updates/reflashes.
# The module dir ($MODDIR) is wiped on each flash; /data/adb/wcs/ is not.
WCS_STATE_DIR="/data/adb/wcs"
MODE_FILE="${WCS_STATE_DIR}/mode_status.txt"
mkdir -p "$WCS_STATE_DIR" 2>/dev/null

# Snapshot history — timestamped config copies + a TSV manifest (append-only,
# oldest-first), so users get real rollback points instead of a single
# silently-overwritten .bak. Capped at SNAP_MAX entries (pruned oldest-first).
SNAP_DIR="${WCS_STATE_DIR}/snapshots"
SNAP_MANIFEST="${SNAP_DIR}/manifest.tsv"
SNAP_MAX=20

# Custom profile — user-built patch from the WebUI's parameter builder.
# Lives in the persistent state dir (not $MODDIR) so it survives module
# updates/reflashes, same as MODE_FILE.
CUSTOM_PATCH_FILE="${WCS_STATE_DIR}/custom.patch"

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

log_json() {
    printf '{"status":"%s","message":"%s"}\n' "$1" "$2"
}

# Escape a value for embedding in a JSON string (strip quotes/newlines).
_esc() { printf '%s' "$1" | tr -d '"' | tr '\n' ' ' | sed 's/[[:space:]]*$//'; }

# Resolve a device codename to its patch-directory alias (e.g. "sunny" ->
# "mojito" because they share hardware). Reads $MODDIR/device_aliases.txt,
# format one "alias=canonical" pair per line, "#" comments allowed.
# This file is the single source of truth for the alias map — customize.sh
# uses the identical file at install time so the mapping never has to be
# kept in sync by hand across two scripts.
resolve_device_alias() {
    rda_device="$1"
    rda_file="$MODDIR/device_aliases.txt"
    if [ -f "$rda_file" ]; then
        rda_match=$(grep -i "^${rda_device}=" "$rda_file" 2>/dev/null | head -1 | cut -d= -f2 | tr -d '[:space:]')
        [ -n "$rda_match" ] && echo "$rda_match" && return
    fi
    # No alias entry -> device codename is used as-is
    echo "$rda_device"
}

# Rewrites module.prop's description to append the currently-applied
# profile (Stock/Balanced/Performance/Custom) with a small emoji marker,
# so it's visible — and eye-catching — on the module card in KernelSU/
# Magisk Manager without opening the WebUI.
# Manager apps re-read module.prop when the module list is shown, so this
# reflects the last-applied profile, not a live value — good enough for
# "what's currently on", which is the point.
# Safe to call anytime: falls back to Stock exactly like get_mode does.
sync_description() {
    sd_prop="${MODDIR}/module.prop"
    [ -f "$sd_prop" ] || return 0

    sd_raw=$(cat "$MODE_FILE" 2>/dev/null | tr -d '[:space:]')
    case "$sd_raw" in
        perf)     sd_emoji="⚡"; sd_tag="Performance" ;;
        balanced) sd_emoji="⚖️"; sd_tag="Balanced" ;;
        custom)   sd_emoji="🛠️"; sd_tag="Custom" ;;
        *)        sd_emoji="📦"; sd_tag="Stock" ;;
    esac

    # Strip any bracketed tag from a previous sync before re-appending, so
    # repeated calls never nest "[⚡ Performance] [⚖️ Balanced]". Matches
    # any trailing "[...]" rather than the exact previous text, since the
    # emoji varies per profile.
    sd_base=$(grep "^description=" "$sd_prop" 2>/dev/null | cut -d= -f2- | sed 's/ \[[^]]*\]$//')
    [ -z "$sd_base" ] && sd_base="Qualcomm Wi-Fi tuning module with WebUI. Patch-based, driver-aware."

    awk -v line="description=${sd_base} [${sd_emoji} ${sd_tag}]" '
        /^description=/ { print line; next }
        { print }
    ' "$sd_prop" > "${sd_prop}.wcs_tmp" && mv "${sd_prop}.wcs_tmp" "$sd_prop"
}

# NOTE ON POSIX PORTABILITY (applies to every function below):
# `local` is a bash/mksh/toybox-sh extension, not part of POSIX sh. Most Android
# ROMs' /system/bin/sh (toybox) supports it, but not all — some minimal AOSP/
# custom-ROM toybox builds do not, causing these vars to silently become GLOBAL
# instead of raising an error. That's the dangerous failure mode: it doesn't
# crash, it just quietly lets locals leak/collide with same-named vars in the
# caller. To make correctness independent of `local` support entirely, every
# function below uses a short per-function variable prefix instead of `local`.
# This guarantees no collision with the top-level global vars used in the
# action `case` block further down (DTYPE, DNAME, CONFIG_FILE, etc.) even
# though the variables are technically global for the life of the process.

# Public entry point: memoizes the (relatively expensive, zcat-using)
# detection logic within this process. This does NOT help across separate
# backend.sh invocations -- each action from the WebUI's runAction() is its
# own fresh 'sh backend.sh <action>' process, so there's no cross-call cache
# to build without persisting to disk (which would risk serving a stale
# driver type after a hot-swap/rebind). It only guards against any future
# code path that ends up calling this twice within a single action.
detect_driver_type() {
    if [ -z "$_ddt_cached_result" ]; then
        _ddt_cached_result=$(_detect_driver_type_impl)
    fi
    echo "$_ddt_cached_result"
}

_detect_driver_type_impl() {
    DEVICE_PATH="${WLAN_SYS}/device"

    # Resolve driver name first — needed by multiple checks below
    ddt_driver_name=""
    [ -L "${DEVICE_PATH}/driver" ] && \
        ddt_driver_name=$(basename "$(readlink "${DEVICE_PATH}/driver" 2>/dev/null)" 2>/dev/null)

    # ---- BLOCKLIST: platform glue / connectivity subsystem drivers ----
    # These appear in /sys/module but are NOT the real Wi-Fi driver.
    # They are platform bus glue — unbinding them causes a kernel panic.
    #   icnss / icnss2  : Qualcomm SNOC/AHB integrated connectivity subsystem
    #   cnss  / cnss2   : Qualcomm PCIe connectivity subsystem
    #   wlan_platform   : Generic Qualcomm platform glue
    case "$ddt_driver_name" in
        icnss|icnss2|cnss|cnss2|wlan_platform)
            echo "builtin"
            return
            ;;
    esac

    # Check 1: /module symlink -> definitely a loadable .ko
    [ -L "${DEVICE_PATH}/driver/module" ] && echo "modular" && return

    # Check 2: /proc/config.gz — definitive source of truth
    # CONFIG_X=y -> compiled into kernel (builtin)
    # CONFIG_X=m -> loadable module (modular)
    if [ -n "$ddt_driver_name" ] && [ -r "/proc/config.gz" ]; then
        ddt_cfg_key=""
        case "$ddt_driver_name" in
            wlan|qca_cld3_wlan|qca_cld_wlan) ddt_cfg_key="CONFIG_WLAN" ;;
            ath10k*)                          ddt_cfg_key="CONFIG_ATH10K" ;;
            ath11k*)                          ddt_cfg_key="CONFIG_ATH11K" ;;
            brcmfmac)                         ddt_cfg_key="CONFIG_BRCMFMAC" ;;
            bcmdhd)                           ddt_cfg_key="CONFIG_BCMDHD" ;;
            iwlwifi)                          ddt_cfg_key="CONFIG_IWLWIFI" ;;
        esac
        if [ -n "$ddt_cfg_key" ]; then
            ddt_cfg_val=$(zcat /proc/config.gz 2>/dev/null | grep "^${ddt_cfg_key}=" | cut -d= -f2)
            case "$ddt_cfg_val" in
                y) echo "builtin";  return ;;
                m) echo "modular";  return ;;
            esac
        fi
    fi

    # Check 3: /sys/module/<name>/sections directory
    # The kernel only creates sections/ for externally loaded .ko modules.
    # It is absent for drivers compiled in with CONFIG=y.
    # /sys/module/<name> itself exists for BOTH cases, so its mere presence
    # is not sufficient — this was the bug that caused the reboot on icnss.
    if [ -n "$ddt_driver_name" ] && [ "$ddt_driver_name" != "." ]; then
        if [ -d "/sys/module/${ddt_driver_name}" ]; then
            if [ -d "/sys/module/${ddt_driver_name}/sections" ]; then
                echo "modular" && return   # sections/ present -> real .ko
            else
                echo "builtin" && return   # no sections/ -> compiled in
            fi
        fi
    fi

    # Check 4: /proc/modules — only lists dynamically loaded modules.
    # If driver_name appears here it is definitely a loaded .ko.
    if [ -n "$ddt_driver_name" ] && [ -f "/proc/modules" ]; then
        grep -q "^${ddt_driver_name} " /proc/modules 2>/dev/null && echo "modular" && return
    fi

    # Check 5: scan known real Wi-Fi loadable module names in /proc/modules
    for kmod in qca_cld3_wlan qca_cld_wlan qca6390 wl bcmdhd ath10k_pci ath11k brcmfmac mt7921e iwlwifi; do
        grep -q "^${kmod} " /proc/modules 2>/dev/null && echo "modular" && return
    done

    # Check 6: subsystem bus type
    # Qualcomm icnss/cnss devices always sit on platform/soc bus
    if [ -L "${DEVICE_PATH}/subsystem" ]; then
        ddt_subsys=$(basename "$(readlink "${DEVICE_PATH}/subsystem" 2>/dev/null)" 2>/dev/null)
        case "$ddt_subsys" in
            platform|soc)     echo "builtin";  return ;;
            pci|usb|sdio|mmc) echo "modular";  return ;;
        esac
    fi

    # Check 7: lsmod — empty output (header only) means no loadable modules
    if command -v lsmod >/dev/null 2>&1; then
        ddt_mod_count=$(lsmod 2>/dev/null | tail -n +2 | wc -l)
        [ "$ddt_mod_count" -eq 0 ] && echo "builtin" && return
    fi

    echo "unknown"
}

get_driver_name() {
    gdn_name="unknown"
    if [ -L "${WLAN_SYS}/device/driver" ]; then
        gdn_name=$(basename "$(readlink "${WLAN_SYS}/device/driver" 2>/dev/null)" 2>/dev/null)
        [ -z "$gdn_name" ] && gdn_name="unknown"
    fi
    echo "$gdn_name"
}

# Resolve the active Wi-Fi config file path.
# During runtime the module overlay is already mounted by the root solution,
# so we just need to find the live (possibly overlaid) config.
find_wifi_config() {
    # IMPORTANT: Always patch the overlay source file inside the module tree,
    # NOT the live mounted path at /<rel>.
    #
    # The root solution bind-mounts $MODDIR/system/<rel> over /<rel> at boot.
    # On some devices (e.g. f2fs block device mounts) the live path
    # /<rel> resolves to the original read-only partition block device,
    # not the overlay file — so patching /<rel> modifies the wrong file.
    # The overlay source at $MODDIR/system/<rel> is always the correct target.

    if [ -f "$MODDIR/config_rel_path.txt" ]; then
        fwc_rel=$(cat "$MODDIR/config_rel_path.txt")

        # Overlay source (system/ prefix) — always patch this one.
        # (A legacy non-"system/"-prefixed fallback for pre-v5.0.4 installs
        # used to live here. Removed: MODDIR is wiped on every flash [see
        # service.sh], so a module update always re-runs customize.sh fresh
        # on the new zip -- there's no in-place upgrade path that could leave
        # a stale pre-v5.0.4 layout underneath current backend.sh.)
        fwc_overlay_system="$MODDIR/system/${fwc_rel}"
        [ -f "$fwc_overlay_system" ] && echo "$fwc_overlay_system" && return
    fi

    # Fallback: search live paths (covers devices without config_rel_path.txt)
    for p in \
        /vendor/etc/wifi/WCNSS_qcom_cfg.ini \
        /system/vendor/etc/wifi/WCNSS_qcom_cfg.ini \
        /data/vendor/wifi/WCNSS_qcom_cfg.ini \
        /odm/vendor/etc/wifi/WCNSS_qcom_cfg.ini \
        /etc/wifi/WCNSS_qcom_cfg.ini; do
        [ -f "$p" ] && echo "$p" && return
    done

    return 1
}

# Resolve the patch directory for this device.
# Reads patch_dir.txt written by customize.sh; falls back to runtime detection.
find_patch_dir() {
    # Use recorded patch dir (most reliable)
    if [ -f "$MODDIR/patch_dir.txt" ]; then
        fpd_pd=$(cat "$MODDIR/patch_dir.txt")
        [ -d "$fpd_pd" ] && echo "$fpd_pd" && return
    fi

    # Runtime fallback (if module was sideloaded or patch_dir.txt is missing)
    fpd_device=$(getprop ro.product.device 2>/dev/null | tr '[:upper:]' '[:lower:]')
    fpd_soc=$(getprop ro.board.platform 2>/dev/null | tr '[:upper:]' '[:lower:]')
    [ -z "$fpd_soc" ] && fpd_soc=$(getprop ro.hardware 2>/dev/null | tr '[:upper:]' '[:lower:]')

    fpd_base="$MODDIR/patches"

    # Device alias resolution — reads the same device_aliases.txt used by
    # customize.sh at install time (see resolve_device_alias() below), so the
    # alias map only has to be maintained in one place.
    fpd_resolved_device=$(resolve_device_alias "$fpd_device")

    [ -d "$fpd_base/devices/$fpd_resolved_device" ] && echo "$fpd_base/devices/$fpd_resolved_device" && return
    [ -d "$fpd_base/soc/$fpd_soc" ]                 && echo "$fpd_base/soc/$fpd_soc"                 && return
    [ -d "$fpd_base/generic_qcom" ]                 && echo "$fpd_base/generic_qcom"                 && return

    return 1
}

# Apply a patch file to a config file.
# Patch format: KEY=VALUE lines; lines starting with # or blank are ignored.
#
# Implementation note: uses awk instead of sed for two reasons:
#   1. Safety — values that contain sed special chars (& | \ newline) are passed
#      as awk variables and never interpolated into a regex/replacement pattern.
#   2. Portability — Android toybox sed does not support \n in replacements, so
#      the END-marker insertion would silently produce literal \n on many devices.
apply_patch() {
    ap_config_file="$1"
    ap_patch_file="$2"

    [ ! -f "$ap_config_file" ] && return 1
    [ ! -f "$ap_patch_file"  ] && return 1

    # Prefer the Rust implementation when its Android binary is packaged.
    # Keep the awk implementation below as a compatibility fallback during
    # the staged migration.
    if [ -x "$MODDIR/wct-backend" ]; then
        "$MODDIR/wct-backend" apply-patch "$ap_config_file" "$ap_patch_file"
        return $?
    fi

    # Unique per-invocation count file (was a fixed /tmp path — a race risk
    # if apply_mode were ever triggered twice concurrently, e.g. a double-tap
    # on the WebUI profile button before it disables itself). WCS_STATE_DIR
    # is already guaranteed to exist (mkdir -p near the top of this script).
    ap_count_file=$(mktemp "${WCS_STATE_DIR}/patch_count.XXXXXX" 2>/dev/null)
    [ -z "$ap_count_file" ] && ap_count_file="${WCS_STATE_DIR}/patch_count.$$"

    # Build associative arrays: keys[key]=value, order[n]=key
    # Then rewrite the config in one awk pass (no repeated file rewrites).
    awk '
        # ── Pass 1: read patch file into arrays ──────────────────────────
        NR == FNR {
            # Skip blank lines and comments
            if ($0 ~ /^[[:space:]]*#/ || $0 ~ /^[[:space:]]*$/) next
            eq = index($0, "=")
            if (eq == 0) next
            k = substr($0, 1, eq-1)
            v = substr($0, eq+1)
            # Trim leading/trailing whitespace from key
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", k)
            if (k == "") next
            if (!(k in seen)) { order[++n] = k; seen[k] = 1 }
            patches[k] = v
            next
        }

        # ── Pass 2: rewrite config lines ─────────────────────────────────
        {
            # Check if this line (active or commented-out) matches a patch key
            test = $0
            gsub(/^[#[:space:]]+/, "", test)        # strip leading # / spaces
            eq = index(test, "=")
            if (eq > 0) {
                k = substr(test, 1, eq-1)
                gsub(/[[:space:]]/, "", k)
                if (k in patches) {
                    print k "=" patches[k]
                    applied[k] = 1
                    next
                }
            }
            # Insert new keys before the END marker
            if ($0 ~ /^END[[:space:]]*$/ || $0 == "END") {
                for (i = 1; i <= n; i++) {
                    k = order[i]
                    if (!(k in applied)) {
                        print k "=" patches[k]
                        applied[k] = 1
                    }
                }
            }
            print
        }

        # ── Pass 3: append any keys not yet written (no END marker) ──────
        END {
            for (i = 1; i <= n; i++) {
                k = order[i]
                if (!(k in applied)) {
                    print k "=" patches[k]
                }
            }
            # Print total applied count to stderr for the caller to capture
            total = 0
            for (k in patches) total++
            print total > "/dev/stderr"
        }
    ' "$ap_patch_file" "$ap_config_file" 2>"$ap_count_file" > "${ap_config_file}.new"

    ap_rc=$?
    if [ $ap_rc -ne 0 ] || [ ! -s "${ap_config_file}.new" ]; then
        rm -f "${ap_config_file}.new" "$ap_count_file"
        return 1
    fi

    # Atomic replace — move so partial writes never leave a truncated config
    mv "${ap_config_file}.new" "$ap_config_file"

    ap_applied_count=$(cat "$ap_count_file" 2>/dev/null | tr -d '[:space:]')
    rm -f "$ap_count_file"
    printf '%d' "${ap_applied_count:-0}"
}

# Remove the oldest snapshot(s) once the manifest exceeds SNAP_MAX entries.
# Manifest is append-only -> oldest entries are always the first lines.
_snapshot_prune() {
    [ -f "$SNAP_MANIFEST" ] || return
    sp_count=$(wc -l < "$SNAP_MANIFEST" 2>/dev/null | tr -d '[:space:]')
    [ -z "$sp_count" ] && sp_count=0
    [ "$sp_count" -le "$SNAP_MAX" ] 2>/dev/null && return

    sp_excess=$((sp_count - SNAP_MAX))
    for sp_id in $(head -n "$sp_excess" "$SNAP_MANIFEST" | cut -f1); do
        rm -f "${SNAP_DIR}/${sp_id}.ini"
    done
    tail -n "$SNAP_MAX" "$SNAP_MANIFEST" > "${SNAP_MANIFEST}.tmp" 2>/dev/null \
        && mv "${SNAP_MANIFEST}.tmp" "$SNAP_MANIFEST"
}

# Copy a config file into the snapshot store and record it in the manifest.
# Args: $1 = label (may be empty -> "Snapshot"), $2 = mode (may be empty ->
# read from MODE_FILE), $3 = config file path (required).
# Echoes the new snapshot id on success; echoes nothing and returns 1 on failure.
create_snapshot() {
    cs_label="$1"
    cs_mode="$2"
    cs_config="$3"

    [ -z "$cs_config" ] || [ ! -f "$cs_config" ] && return 1

    mkdir -p "$SNAP_DIR" 2>/dev/null

    cs_epoch=$(date +%s 2>/dev/null)
    [ -z "$cs_epoch" ] && cs_epoch=0
    # PID suffix guards against two snapshots landing in the same second.
    cs_id="${cs_epoch}_$$"
    cs_dest="${SNAP_DIR}/${cs_id}.ini"

    cp "$cs_config" "$cs_dest" 2>/dev/null || return 1

    [ -z "$cs_mode" ] && cs_mode=$(cat "$MODE_FILE" 2>/dev/null | tr -d '[:space:]')
    [ -z "$cs_mode" ] && cs_mode="stock"
    [ -z "$cs_label" ] && cs_label="Snapshot"

    cs_size=$(wc -c < "$cs_dest" 2>/dev/null | tr -d '[:space:]')
    [ -z "$cs_size" ] && cs_size=0

    # Manifest line: id<TAB>epoch<TAB>label<TAB>mode<TAB>size
    printf '%s\t%s\t%s\t%s\t%s\n' \
        "$cs_id" "$cs_epoch" "$(_esc "$cs_label")" "$cs_mode" "$cs_size" >> "$SNAP_MANIFEST"

    _snapshot_prune
    echo "$cs_id"
}

# ---------------------------------------------------------------------------
# Actions
# ---------------------------------------------------------------------------

case "$1" in

    # -----------------------------------------------------------------------
    "get_driver_type")
        DTYPE=$(detect_driver_type)
        DNAME=$(get_driver_name)
        PATCH_DIR=$(find_patch_dir)
        PATCH_SOURCE="none"
        [ -f "$MODDIR/patch_source.txt" ] && PATCH_SOURCE=$(cat "$MODDIR/patch_source.txt")
        printf '{"status":"success","driver_type":"%s","driver_name":"%s","patch_source":"%s"}\n' \
            "$DTYPE" "$DNAME" "$PATCH_SOURCE"
        ;;

    # -----------------------------------------------------------------------
    # -----------------------------------------------------------------------
    # Re-syncs module.prop's description to the currently saved profile.
    # Called from service.sh (boot) and customize.sh (install) — anywhere
    # outside a WebUI action that needs the module card kept up to date.
    "sync_description")
        sync_description
        log_json "success" "Description synced."
        ;;

    "apply_mode")
        MODE="$2"

        # -- Validate mode --
        case "$MODE" in
            perf|balanced|stock) ;;
            *) log_json "error" "Unknown mode: $MODE"; exit 1 ;;
        esac

        # -- Detect driver once (used in both stock-restore and apply paths) --
        DTYPE=$(detect_driver_type)
        DNAME=$(get_driver_name)
        PATCH_SOURCE="none"
        [ -f "$MODDIR/patch_source.txt" ] && PATCH_SOURCE=$(cat "$MODDIR/patch_source.txt")

        # -- Find config --
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Wi-Fi config file not found. Module may not be installed correctly."
            exit 1
        fi

        # -- Backup once (legacy single-slot stock backup) --
        [ ! -f "${CONFIG_FILE}.bak" ] && cp "$CONFIG_FILE" "${CONFIG_FILE}.bak"

        # -- Auto-snapshot before an actual mode change (safety net for the
        #    snapshot history feature) — skip if re-applying the same mode --
        PREV_MODE=$(cat "$MODE_FILE" 2>/dev/null | tr -d '[:space:]')
        [ "$PREV_MODE" != "$MODE" ] && create_snapshot "auto: before ${MODE}" "$PREV_MODE" "$CONFIG_FILE" >/dev/null

        if [ "$MODE" = "stock" ]; then
            if [ -f "${CONFIG_FILE}.bak" ]; then
                cp "${CONFIG_FILE}.bak" "$CONFIG_FILE"
                sync
                echo "stock" > "$MODE_FILE"
                sync_description
                printf '{"status":"success","message":"Stock config restored.","driver_type":"%s","driver_name":"%s","params_applied":0}\n' \
                    "$DTYPE" "$DNAME"
            else
                log_json "error" "Backup not found. Cannot restore stock config."
                exit 1
            fi
            exit 0
        fi

        # -- Find patch file --
        PATCH_DIR=$(find_patch_dir)
        if [ -z "$PATCH_DIR" ]; then
            log_json "error" "No patch directory found for this device. See patches/README.md."
            exit 1
        fi

        PATCH_FILE="$PATCH_DIR/${MODE}.patch"
        if [ ! -f "$PATCH_FILE" ]; then
            log_json "error" "Patch file missing: ${PATCH_FILE}"
            exit 1
        fi

        # -- Apply patch --
        N=$(apply_patch "$CONFIG_FILE" "$PATCH_FILE")
        sync
        echo "$MODE" > "$MODE_FILE"
        sync_description

        printf '{"status":"success","message":"Mode %s applied (%s params).","driver_type":"%s","driver_name":"%s","patch_source":"%s","params_applied":%s}\n' \
            "$MODE" "$N" "$DTYPE" "$DNAME" "$PATCH_SOURCE" "${N:-0}"
        ;;

    # -----------------------------------------------------------------------
    "get_patch_info")
        PATCH_DIR=$(find_patch_dir)
        PATCH_SOURCE="none"
        [ -f "$MODDIR/patch_source.txt" ] && PATCH_SOURCE=$(cat "$MODDIR/patch_source.txt")

        DEVICE=$(getprop ro.product.device 2>/dev/null)
        SOC=$(getprop ro.board.platform 2>/dev/null)
        [ -z "$SOC" ] && SOC=$(getprop ro.hardware 2>/dev/null)

        PERF_COUNT=0
        BAL_COUNT=0
        if [ -n "$PATCH_DIR" ]; then
            [ -f "$PATCH_DIR/perf.patch" ]     && PERF_COUNT=$(grep -cE "^[^#[:space:]].*=" "$PATCH_DIR/perf.patch" 2>/dev/null || echo 0)
            [ -f "$PATCH_DIR/balanced.patch" ] && BAL_COUNT=$(grep -cE "^[^#[:space:]].*=" "$PATCH_DIR/balanced.patch" 2>/dev/null || echo 0)
        fi

        printf '{"status":"success","device":"%s","soc":"%s","patch_source":"%s","perf_params":%s,"balanced_params":%s}\n' \
            "${DEVICE:-unknown}" "${SOC:-unknown}" "$PATCH_SOURCE" "$PERF_COUNT" "$BAL_COUNT"
        ;;

    # -----------------------------------------------------------------------
    "stats")
        RSSI="--" SPEED="--" FREQ="--" SSID="--"

        export PATH=/vendor/bin:/system/bin:/system/xbin:$PATH

        # --- Method 1: cmd wifi status ---
        # Single-line WifiInfo output, available on all Android 11+
        # Format: WifiInfo: SSID: "name", ..., RSSI: -37, Link speed: 433Mbps, Frequency: 5745MHz, ...
        if command -v cmd >/dev/null 2>&1; then
            CMD_OUT=$(cmd wifi status 2>/dev/null | grep "^WifiInfo:")
            if [ -n "$CMD_OUT" ]; then
                SSID_RAW=$(printf '%s' "$CMD_OUT"  | grep -o 'SSID: "[^"]*"'      | head -1 | cut -d'"' -f2)
                RSSI_RAW=$(printf '%s' "$CMD_OUT"  | grep -o 'RSSI: -\{0,1\}[0-9]*' | head -1 | awk '{print $2}')
                FREQ_RAW=$(printf '%s' "$CMD_OUT"  | grep -o 'Frequency: [0-9]*'  | head -1 | awk '{print $2}')
                SPEED_RAW=$(printf '%s' "$CMD_OUT" | grep -o 'Link speed: [0-9]*' | head -1 | awk '{print $3}')
                [ -n "$SSID_RAW"  ] && SSID="$SSID_RAW"
                [ -n "$RSSI_RAW"  ] && RSSI="${RSSI_RAW} dBm"
                [ -n "$FREQ_RAW"  ] && FREQ="${FREQ_RAW} MHz"
                [ -n "$SPEED_RAW" ] && SPEED="${SPEED_RAW} Mbps"
            fi
        fi

        # --- Method 2: dumpsys wifi mWifiInfo (fallback) ---
        # mWifiInfo line may have leading whitespace on some Android versions
        if [ "$RSSI" = "--" ]; then
            if command -v dumpsys >/dev/null 2>&1; then
                DMP_OUT=$(dumpsys wifi 2>/dev/null | grep -m1 "mWifiInfo" | sed 's/^[[:space:]]*//')
                [ -z "$DMP_OUT" ] && DMP_OUT=$(dumpsys wifi 2>/dev/null | grep -m1 "mConnectionInfo" | sed 's/^[[:space:]]*//')
                if [ -n "$DMP_OUT" ]; then
                    SSID_RAW=$(printf '%s' "$DMP_OUT"  | grep -o 'SSID: "[^"]*"'         | head -1 | cut -d'"' -f2)
                    RSSI_RAW=$(printf '%s' "$DMP_OUT"  | grep -o 'RSSI: -\{0,1\}[0-9]*'  | head -1 | awk '{print $2}')
                    FREQ_RAW=$(printf '%s' "$DMP_OUT"  | grep -o 'Frequency: [0-9]*'      | head -1 | awk '{print $2}')
                    SPEED_RAW=$(printf '%s' "$DMP_OUT" | grep -o 'Link speed: [0-9]*'     | head -1 | awk '{print $3}')
                    [ -n "$SSID_RAW"  ] && [ "$SSID"  = "--" ] && SSID="$SSID_RAW"
                    [ -n "$RSSI_RAW"  ] && [ "$RSSI"  = "--" ] && RSSI="${RSSI_RAW} dBm"
                    [ -n "$FREQ_RAW"  ] && [ "$FREQ"  = "--" ] && FREQ="${FREQ_RAW} MHz"
                    [ -n "$SPEED_RAW" ] && [ "$SPEED" = "--" ] && SPEED="${SPEED_RAW} Mbps"
                fi
            fi
        fi

        # --- Method 3: wpa_cli signal_poll (only if binary exists) ---
        if [ "$RSSI" = "--" ] && command -v wpa_cli >/dev/null 2>&1; then
            for WPA_SOCK in \
                "/data/vendor/wifi/wpa/sockets/wlan0" \
                "/data/vendor/wifi/wpa/wlan0" \
                "/data/vendor/wifi/wpa_supplicant/sockets/wlan0" \
                "/data/vendor/wifi/wpa_supplicant/wlan0" \
                "/data/misc/wifi/sockets/wlan0"; do
                [ -S "$WPA_SOCK" ] || [ -e "$WPA_SOCK" ] || continue
                WPA_DIR=$(dirname "$WPA_SOCK")
                POLL=$(wpa_cli -i "$WLAN_DEV" -p "$WPA_DIR" signal_poll 2>/dev/null)
                if [ -n "$POLL" ]; then
                    RSSI_RAW=$(printf '%s' "$POLL" | grep "^RSSI="     | cut -d= -f2)
                    FREQ_RAW=$(printf '%s' "$POLL" | grep "^FREQUENCY=" | cut -d= -f2)
                    SPEED_RAW=$(printf '%s' "$POLL" | grep "^LINKSPEED=" | cut -d= -f2)
                    [ -n "$RSSI_RAW"  ] && RSSI="${RSSI_RAW} dBm"
                    [ -n "$FREQ_RAW"  ] && FREQ="${FREQ_RAW} MHz"
                    [ -n "$SPEED_RAW" ] && SPEED="${SPEED_RAW} Mbps"
                fi
                STATUS=$(wpa_cli -i "$WLAN_DEV" -p "$WPA_DIR" status 2>/dev/null)
                SSID_RAW=$(printf '%s' "$STATUS" | grep "^ssid=" | cut -d= -f2)
                [ -n "$SSID_RAW" ] && [ "$SSID" = "--" ] && SSID="$SSID_RAW"
                break
            done
        fi

        printf '{"rssi":"%s","speed":"%s","freq":"%s","ssid":"%s"}\n' \
            "$RSSI" "$SPEED" "$FREQ" "$SSID"
        ;;

    # -----------------------------------------------------------------------
    "soft_reset")
        DTYPE=$(detect_driver_type)
        DNAME=$(get_driver_name)

        if [ "$DTYPE" = "builtin" ]; then
            printf '{"status":"builtin","driver_type":"builtin","driver_name":"%s","message":"Built-in driver (%s) cannot be reloaded at runtime. Config written — reboot required."}\n' \
                "$DNAME" "$DNAME"
            exit 0
        fi

        if [ "$DTYPE" = "unknown" ]; then
            log_json "warning" "Driver type undetermined. Skipping reload to avoid instability."
            exit 0
        fi

        DEVICE_PATH="${WLAN_SYS}/device"
        [ ! -L "$DEVICE_PATH" ] && { log_json "error" "wlan0 device path not found."; exit 1; }

        DEVICE=$(basename "$(readlink "${DEVICE_PATH}"        2>/dev/null)" 2>/dev/null)
        DRIVER=$(basename "$(readlink "${DEVICE_PATH}/driver" 2>/dev/null)" 2>/dev/null)
        BUS=$(basename    "$(readlink "${DEVICE_PATH}/subsystem" 2>/dev/null)" 2>/dev/null)

        if [ -z "$DEVICE" ] || [ -z "$DRIVER" ] || [ -z "$BUS" ]; then
            log_json "error" "Could not resolve device/driver/bus paths for reload."
            exit 1
        fi

        BIND_PATH="/sys/bus/${BUS}/drivers/${DRIVER}"
        [ ! -d "$BIND_PATH" ] && { log_json "error" "Bind path not found: ${BIND_PATH}"; exit 1; }

        svc wifi disable >/dev/null 2>&1
        sleep 1
        echo "$DEVICE" > "${BIND_PATH}/unbind" 2>/dev/null
        sleep 1
        echo "$DEVICE" > "${BIND_PATH}/bind"   2>/dev/null
        sleep 1
        svc wifi enable >/dev/null 2>&1

        printf '{"status":"success","driver_type":"modular","driver_name":"%s","message":"Driver %s reloaded on %s bus. Wi-Fi re-enabled."}\n' \
            "$DRIVER" "$DRIVER" "$BUS"
        ;;

    # -----------------------------------------------------------------------
    "get_driver_info")
        # Detailed driver evidence dump — for debugging detection on new devices
        DEVICE_PATH="${WLAN_SYS}/device"
        DNAME=$(get_driver_name)
        DTYPE=$(detect_driver_type)

        # /proc/config.gz
        KCONF_WLAN="unavailable"
        KCONF_DRIVER="unavailable"
        if [ -f "/proc/config.gz" ]; then
            KCONF_WLAN=$(zcat /proc/config.gz 2>/dev/null | grep "^CONFIG_WLAN=" | head -1 || echo "not_found")
            CFG_KEY=$(printf '%s' "$DNAME" | tr '[:lower:]' '[:upper:]')
            KCONF_DRIVER=$(zcat /proc/config.gz 2>/dev/null | grep "^CONFIG_${CFG_KEY}=" | head -1 || echo "not_found")
        fi

        # /sys/module sections
        SECTIONS="no_module_dir"
        [ -d "/sys/module/${DNAME}" ] && {
            [ -d "/sys/module/${DNAME}/sections" ] && SECTIONS="present" || SECTIONS="absent"
        }

        # /proc/modules
        PROC_MOD="not_found"
        [ -f "/proc/modules" ] && grep -q "^${DNAME} " /proc/modules 2>/dev/null && PROC_MOD="found"

        # /module symlink
        MOD_SYMLINK="absent"
        [ -L "${DEVICE_PATH}/driver/module" ] && MOD_SYMLINK="present"

        # subsystem
        SUBSYS="unknown"
        [ -L "${DEVICE_PATH}/subsystem" ] && \
            SUBSYS=$(basename "$(readlink "${DEVICE_PATH}/subsystem" 2>/dev/null)" 2>/dev/null)

        # lsmod empty?
        LSMOD_EMPTY="unknown"
        [ -f "/proc/modules" ] && {
            [ -s "/proc/modules" ] && LSMOD_EMPTY="no" || LSMOD_EMPTY="yes"
        }

        # ── Chip identification ──────────────────────────────────────────────

        # 1. PCI vendor:device ID (most precise — QCA6390=17cb:1101, WCN6855=17cb:1103, etc.)
        CHIP_PCI="unknown"
        for pci_dev in /sys/bus/pci/devices/*/; do
            if [ -f "${pci_dev}class" ]; then
                cls=$(cat "${pci_dev}class" 2>/dev/null)
                # PCI class 0x028000 = Network / Wireless
                case "$cls" in
                    0x028000|0x028900|0x020000)
                        vid=$(cat "${pci_dev}vendor" 2>/dev/null | sed 's/0x//')
                        did=$(cat "${pci_dev}device" 2>/dev/null | sed 's/0x//')
                        CHIP_PCI="${vid}:${did}"
                        break
                        ;;
                esac
            fi
        done

        # 2. SDIO/MMC modalias (QCA6174=sdio:c00v02D0d0301, etc.)
        CHIP_SDIO="unknown"
        for mmc_dev in /sys/bus/sdio/devices/*/; do
            [ -f "${mmc_dev}modalias" ] && {
                CHIP_SDIO=$(cat "${mmc_dev}modalias" 2>/dev/null)
                break
            }
        done
        # Also check mmc bus directly
        if [ "$CHIP_SDIO" = "unknown" ]; then
            for mmc_dev in /sys/bus/mmc/devices/mmc*/*/; do
                [ -f "${mmc_dev}modalias" ] && {
                    CHIP_SDIO=$(cat "${mmc_dev}modalias" 2>/dev/null)
                    break
                }
            done
        fi

        # 3. Device-tree compatible string (e.g. "qcom,wcn3990-wifi", "qcom,qca6390")
        CHIP_DT="unknown"
        for dt_compat in \
            "${DEVICE_PATH}/of_node/compatible" \
            "${DEVICE_PATH}/../of_node/compatible" \
            "/sys/firmware/devicetree/base/soc/wifi/compatible" \
            "/sys/firmware/devicetree/base/soc/qcom,wcnss-wlan/compatible"; do
            [ -f "$dt_compat" ] && {
                CHIP_DT=$(cat "$dt_compat" 2>/dev/null | tr '\0' ',' | sed 's/,$//')
                [ -n "$CHIP_DT" ] && break
            }
        done
        # Also search all DT nodes for wcn/wlan/qca compatible strings
        if [ "$CHIP_DT" = "unknown" ] || printf '%s' "$CHIP_DT" | grep -q "^qcom,icnss"; then
            DT_SEARCH=$(find /sys/firmware/devicetree/base -name "compatible" 2>/dev/null \
                | xargs grep -rl "wcn\|qca.*wifi\|wil6" 2>/dev/null | head -1)
            [ -n "$DT_SEARCH" ] && \
                CHIP_DT=$(cat "$DT_SEARCH" 2>/dev/null | tr '\0' ',' | sed 's/,$//')
        fi

        # 3b. SoC identity — key for SNOC/icnss devices (WCN3990 lives on SDM660/SDM665/etc.)
        SOC_ID="unknown"
        SOC_MACHINE="unknown"
        SOC_FAMILY="unknown"
        [ -f "/sys/devices/soc0/soc_id"  ] && SOC_ID=$(cat /sys/devices/soc0/soc_id 2>/dev/null)
        [ -f "/sys/devices/soc0/machine" ] && SOC_MACHINE=$(cat /sys/devices/soc0/machine 2>/dev/null)
        [ -f "/sys/devices/soc0/family"  ] && SOC_FAMILY=$(cat /sys/devices/soc0/family 2>/dev/null)

        # 3c. BDF (board data file) — filename encodes chip + board variant
        # Sourced from firmware dir or dmesg cnss-daemon log
        BDF_FILE="unknown"
        # Check firmware directory
        for fw_dir in /vendor/firmware/wlan/qca_cld /vendor/firmware/wlan \
                      /firmware/wlan /vendor/etc/wifi; do
            bdf=$(ls "${fw_dir}"/bdf_*.bin 2>/dev/null | head -1)
            [ -n "$bdf" ] && { BDF_FILE=$(basename "$bdf"); break; }
        done
        # Fallback: dmesg BDF log line from cnss-daemon
        if [ "$BDF_FILE" = "unknown" ]; then
            BDF_FILE=$(dmesg 2>/dev/null \
                | grep -i "wlfw_send_bdf_download_req.*bdf_\|BDF file.*bdf_" \
                | grep -v "regdb" \
                | tail -1 \
                | grep -o 'bdf[^[:space:]]*\.bin' | head -1)
            [ -z "$BDF_FILE" ] && BDF_FILE="unknown"
        fi

        # 3d. WCSS memory address from icnss device path — unique per SoC
        WCSS_ADDR="unknown"
        icnss_dev=$(find /sys/devices -maxdepth 5 -name "*icnss*" -type d 2>/dev/null | head -1)
        if [ -n "$icnss_dev" ]; then
            WCSS_ADDR=$(basename "$icnss_dev" | grep -o '[0-9a-f]*\.qcom,icnss' | cut -d. -f1)
            [ -z "$WCSS_ADDR" ] && WCSS_ADDR="unknown"
        fi

        # 4. Firmware version from wpa_cli / iw
        FW_VER="unknown"
        for WPA_SOCK in \
            "/data/vendor/wifi/wpa/sockets/wlan0" \
            "/data/vendor/wifi/wpa/wlan0" \
            "/data/vendor/wifi/wpa_supplicant/sockets/wlan0" \
            "/data/vendor/wifi/wpa_supplicant/wlan0" \
            "/data/misc/wifi/sockets/wlan0"; do
            [ -S "$WPA_SOCK" ] || [ -e "$WPA_SOCK" ] || continue
            WPA_DIR=$(dirname "$WPA_SOCK")
            FW_VER=$(wpa_cli -i "$WLAN_DEV" -p "$WPA_DIR" status 2>/dev/null \
                | grep -i "^fw_version\|^firmware_version\|^wifi_generation" \
                | head -1 | cut -d= -f2 | tr -d ' ')
            [ -n "$FW_VER" ] && break
        done
        # Fallback: iw dev info
        if [ "$FW_VER" = "unknown" ] || [ -z "$FW_VER" ]; then
            FW_VER=$(iw dev "$WLAN_DEV" info 2>/dev/null \
                | grep -i "firmware\|wiphy" | head -1 | sed 's/^[[:space:]]*//')
            [ -z "$FW_VER" ] && FW_VER="unknown"
        fi

        # 5. Hardware revision from sysfs uevent
        CHIP_HW_REV="unknown"
        if [ -f "${DEVICE_PATH}/uevent" ]; then
            CHIP_HW_REV=$(grep -i "^PCI_ID\|^SDIO_ID\|^OF_COMPATIBLE\|^DRIVER\b" \
                "${DEVICE_PATH}/uevent" 2>/dev/null | head -3 | tr '\n' ' ')
            [ -z "$CHIP_HW_REV" ] && CHIP_HW_REV="unknown"
        fi

        # 6. Chip name lookup — PCI ID first, then SoC ID for SNOC devices, then DT
        CHIP_NAME="unknown"
        case "$CHIP_PCI" in
            17cb:1101) CHIP_NAME="QCA6390" ;;
            17cb:1103) CHIP_NAME="WCN6855" ;;
            17cb:1104) CHIP_NAME="WCN6750" ;;
            17cb:1110) CHIP_NAME="QCA6490" ;;
            17cb:1112) CHIP_NAME="WCN7850" ;;
            17cb:0042) CHIP_NAME="QCA6174A" ;;
            168c:003e) CHIP_NAME="QCA6174" ;;
            168c:0041) CHIP_NAME="QCA9377" ;;
            168c:0042) CHIP_NAME="QCA9984" ;;
            168c:0046) CHIP_NAME="QCA9887" ;;
            168c:0056) CHIP_NAME="QCA9888" ;;
            168c:0050) CHIP_NAME="QCA10.2" ;;
            *:*)       CHIP_NAME="PCI-${CHIP_PCI}" ;;
        esac

        # SNOC/icnss devices have no PCI — identify by SoC ID instead.
        # Source: linux/drivers/soc/qcom/socinfo.c + linux/include/dt-bindings/arm/qcom,ids.h
        # Wi-Fi chip per SoC sourced from Qualcomm product pages and kernel DT files.
        #
        # WCN3615/WCN3620  — MSM8916/MSM8952/MSM8953 era (SNOC, very old)
        # WCN3680B          — SDM630/660/636 (SNOC)
        # WCN3990           — SDM665/SDM710/SM6150/SM6125/SM6115 (SNOC)
        # WCN3980           — SDM845 (SNOC)
        # WCN3998           — SM8150/SM7150/SM8250/SM7225 (SNOC)
        # WCN6750           — SM6375/SM7325/SM7350 (SNOC, Wi-Fi 6E)
        # WCN6855           — SM8350/SM8450/SM8475/SM7450 (PCIe primary, SNOC fallback)
        # WCN7850/WCN7851  — SM8550/SM8650/SM8750/SM7550/SM7675 (PCIe primary, SNOC fallback)
        if [ "$CHIP_NAME" = "unknown" ] && [ "$DNAME" = "icnss" -o "$SUBSYS" = "platform" ]; then
            # SoC ID 394 is ambiguous between SDM665/Trinket and SD732G/Lagoon
            # (both report the same soc_id) — disambiguate by machine name
            # before falling back to the flat chip_map.tsv lookup below.
            if [ "$SOC_ID" = "394" ]; then
                case "$SOC_MACHINE" in
                    TRINKET|trinket) CHIP_NAME="WCN3990 (SDM665/Trinket)" ;;
                    LAGOON|lagoon)   CHIP_NAME="WCN3998 (SD732G/Lagoon)" ;;
                    *)               CHIP_NAME="WCN3990/WCN3998 (SoC 394/${SOC_MACHINE})" ;;
                esac
            else
                # Flat lookup against chip_map.tsv (see that file for format/sources).
                # Kept out of shell logic so contributing a new SoC ID is a
                # one-line data edit instead of a shell patch.
                if [ -f "$MODDIR/chip_map.tsv" ]; then
                    CHIP_NAME=$(awk -F'\t' -v id="$SOC_ID" \
                        '$0 !~ /^#/ && $0 !~ /^[[:space:]]*$/ && $1 == id { print $2; exit }' \
                        "$MODDIR/chip_map.tsv")
                    [ -z "$CHIP_NAME" ] && CHIP_NAME="unknown"
                fi
            fi

            # Fallback: WCSS memory address (unique per SoC, used when the
            # SoC ID itself isn't in chip_map.tsv yet).
            if [ "$CHIP_NAME" = "unknown" ]; then
                case "$WCSS_ADDR" in
                    c800000)  CHIP_NAME="WCN3990 (SNOC@c800000)" ;;
                    18800000) CHIP_NAME="WCN3998 (SNOC@18800000)" ;;
                    a000000)  CHIP_NAME="WCN3990 (SNOC@a000000)" ;;
                    18900000) CHIP_NAME="WCN6750 (SNOC@18900000)" ;;
                    *)
                        [ -n "$SOC_ID" ] && [ "$SOC_ID" != "unknown" ] && \
                            CHIP_NAME="WCN-SNOC (SoC ${SOC_ID})" ;;
                esac
            fi
        fi

        # Fallback: extract chip name token from DT compatible
        if [ "$CHIP_NAME" = "unknown" ] && [ "$CHIP_DT" != "unknown" ]; then
            CHIP_NAME=$(printf '%s' "$CHIP_DT" \
                | grep -o 'qca[0-9a-zA-Z_-]*\|wcn[0-9a-zA-Z_-]*\|qcn[0-9a-zA-Z_-]*\|wil[0-9a-zA-Z_-]*' \
                | head -1 | tr '[:lower:]' '[:upper:]' | tr '-' '_')
            [ -z "$CHIP_NAME" ] && CHIP_NAME="unknown"
        fi

        printf '{"status":"success","driver_name":"%s","driver_type":"%s","kconf_wlan":"%s","kconf_driver":"%s","sys_module_sections":"%s","proc_modules_entry":"%s","module_symlink":"%s","subsystem":"%s","lsmod_empty":"%s","chip_name":"%s","chip_pci_id":"%s","chip_sdio_id":"%s","chip_dt_compat":"%s","fw_version":"%s","hw_uevent":"%s","soc_id":"%s","soc_machine":"%s","soc_family":"%s","bdf_file":"%s","wcss_addr":"%s"}\n' \
            "$(_esc "$DNAME")" "$(_esc "$DTYPE")" \
            "$(_esc "$KCONF_WLAN")" "$(_esc "$KCONF_DRIVER")" \
            "$(_esc "$SECTIONS")" "$(_esc "$PROC_MOD")" \
            "$(_esc "$MOD_SYMLINK")" "$(_esc "$SUBSYS")" "$(_esc "$LSMOD_EMPTY")" \
            "$(_esc "$CHIP_NAME")" "$(_esc "$CHIP_PCI")" \
            "$(_esc "$CHIP_SDIO")" "$(_esc "$CHIP_DT")" \
            "$(_esc "$FW_VER")" "$(_esc "$CHIP_HW_REV")" \
            "$(_esc "$SOC_ID")" "$(_esc "$SOC_MACHINE")" "$(_esc "$SOC_FAMILY")" \
            "$(_esc "$BDF_FILE")" "$(_esc "$WCSS_ADDR")"
        ;;

    # -----------------------------------------------------------------------
    "get_version")
        VERSION=$(grep "^version=" "$MODDIR/module.prop" 2>/dev/null | cut -d= -f2)
        [ -z "$VERSION" ] && VERSION="unknown"
        printf '{"status":"success","version":"%s"}\n' "$VERSION"
        ;;

    # -----------------------------------------------------------------------
    "read_config")
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Config file not found."
            exit 1
        fi
        LINES=$(wc -l < "$CONFIG_FILE" 2>/dev/null || echo 0)
        # Encode content as base64 to safely pass through JSON
        CONTENT=$(base64 "$CONFIG_FILE" 2>/dev/null | tr -d '\n')
        printf '{"status":"success","path":"%s","lines":%s,"content":"%s"}\n'             "$CONFIG_FILE" "$LINES" "$CONTENT"
        ;;

    # -----------------------------------------------------------------------
    "write_config")
        # $2 is base64-encoded config content
        B64="$2"
        if [ -z "$B64" ]; then
            log_json "error" "No content provided."
            exit 1
        fi
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Config file not found."
            exit 1
        fi
        # Backup before first write if not already done
        [ ! -f "${CONFIG_FILE}.bak" ] && cp "$CONFIG_FILE" "${CONFIG_FILE}.bak"
        # Decode to a temp file first — atomic replace prevents half-written config
        # if the process is killed mid-write
        TMP_WRITE="${CONFIG_FILE}.wcs_tmp"
        printf '%s' "$B64" | base64 -d > "$TMP_WRITE" 2>/dev/null
        if [ $? -ne 0 ] || [ ! -s "$TMP_WRITE" ]; then
            rm -f "$TMP_WRITE"
            log_json "error" "Failed to decode or write config."
            exit 1
        fi
        mv "$TMP_WRITE" "$CONFIG_FILE"
        sync
        LINES=$(wc -l < "$CONFIG_FILE" 2>/dev/null || echo 0)
        printf '{"status":"success","message":"Config written.","lines":%s}\n' "$LINES"
        ;;

    # -----------------------------------------------------------------------
    "restore_backup")
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Config file not found."
            exit 1
        fi
        if [ ! -f "${CONFIG_FILE}.bak" ]; then
            log_json "error" "No backup found. Apply a profile first to create one."
            exit 1
        fi
        cp "${CONFIG_FILE}.bak" "$CONFIG_FILE"
        sync
        log_json "success" "Stock backup restored."
        ;;

    # -----------------------------------------------------------------------
    "snapshot_create")
        SC_LABEL="$2"
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Config file not found."
            exit 1
        fi
        SC_ID=$(create_snapshot "$SC_LABEL" "" "$CONFIG_FILE")
        if [ -z "$SC_ID" ]; then
            log_json "error" "Failed to create snapshot."
            exit 1
        fi
        printf '{"status":"success","id":"%s","message":"Snapshot saved."}\n' "$SC_ID"
        ;;

    # -----------------------------------------------------------------------
    "snapshot_list")
        mkdir -p "$SNAP_DIR" 2>/dev/null
        if [ ! -s "$SNAP_MANIFEST" ]; then
            printf '{"status":"success","snapshots":[]}\n'
        else
            SL_JSON=$(awk -F'\t' '
                {
                    id[NR]=$1; ep[NR]=$2; lb[NR]=$3; md[NR]=$4; sz[NR]=$5; n=NR
                }
                END {
                    printf "["
                    first = 1
                    # Newest first — manifest is append-only oldest-first.
                    for (i = n; i >= 1; i--) {
                        if (!first) printf ","
                        first = 0
                        printf "{\"id\":\"%s\",\"epoch\":%s,\"label\":\"%s\",\"mode\":\"%s\",\"size\":%s}", \
                            id[i], ep[i], lb[i], md[i], sz[i]
                    }
                    printf "]"
                }
            ' "$SNAP_MANIFEST")
            printf '{"status":"success","snapshots":%s}\n' "$SL_JSON"
        fi
        ;;

    # -----------------------------------------------------------------------
    "snapshot_restore")
        SR_ID="$2"
        if [ -z "$SR_ID" ]; then
            log_json "error" "No snapshot id provided."
            exit 1
        fi
        SR_SRC="${SNAP_DIR}/${SR_ID}.ini"
        if [ ! -f "$SR_SRC" ]; then
            log_json "error" "Snapshot not found (it may have been pruned)."
            exit 1
        fi
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Config file not found."
            exit 1
        fi
        # Safety net: snapshot the current live state before overwriting it,
        # so restoring is itself undoable.
        create_snapshot "auto: before restore" "" "$CONFIG_FILE" >/dev/null
        cp "$SR_SRC" "$CONFIG_FILE"
        sync
        DTYPE=$(detect_driver_type)
        printf '{"status":"success","message":"Snapshot restored.","driver_type":"%s"}\n' "$DTYPE"
        ;;

    # -----------------------------------------------------------------------
    "snapshot_delete")
        SD_ID="$2"
        if [ -z "$SD_ID" ]; then
            log_json "error" "No snapshot id provided."
            exit 1
        fi
        if [ -f "$SNAP_MANIFEST" ]; then
            awk -F'\t' -v id="$SD_ID" '$1 != id' "$SNAP_MANIFEST" > "${SNAP_MANIFEST}.tmp" 2>/dev/null \
                && mv "${SNAP_MANIFEST}.tmp" "$SNAP_MANIFEST"
        fi
        rm -f "${SNAP_DIR}/${SD_ID}.ini"
        log_json "success" "Snapshot deleted."
        ;;

    # -----------------------------------------------------------------------
    # $2 is base64-encoded patch text (KEY=VALUE lines) built by the WebUI's
    # Custom Profile Builder from only the parameters the user opted into —
    # unmentioned keys are left exactly as the config currently has them.
    "apply_custom")
        B64="$2"
        if [ -z "$B64" ]; then
            log_json "error" "No parameters selected."
            exit 1
        fi

        PATCH_TEXT=$(printf '%s' "$B64" | base64 -d 2>/dev/null)
        if [ $? -ne 0 ] || [ -z "$PATCH_TEXT" ]; then
            log_json "error" "Failed to decode custom profile."
            exit 1
        fi

        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ]; then
            log_json "error" "Wi-Fi config file not found. Module may not be installed correctly."
            exit 1
        fi

        # Stock backup, once
        [ ! -f "${CONFIG_FILE}.bak" ] && cp "$CONFIG_FILE" "${CONFIG_FILE}.bak"

        # Every custom apply is a checkpoint (unlike perf/balanced, the values
        # themselves can differ between applies even while staying in "custom"
        # mode) — the SNAP_MAX cap keeps this bounded.
        create_snapshot "auto: before custom" "" "$CONFIG_FILE" >/dev/null

        printf '%s\n' "$PATCH_TEXT" > "$CUSTOM_PATCH_FILE"

        DTYPE=$(detect_driver_type)
        DNAME=$(get_driver_name)
        N=$(apply_patch "$CONFIG_FILE" "$CUSTOM_PATCH_FILE")
        sync
        echo "custom" > "$MODE_FILE"
        sync_description

        printf '{"status":"success","message":"Custom profile applied (%s params).","driver_type":"%s","driver_name":"%s","params_applied":%s}\n' \
            "$N" "$DTYPE" "$DNAME" "${N:-0}"
        ;;

    # -----------------------------------------------------------------------
    # Returns the last-saved custom profile so the WebUI builder can restore
    # checkbox/slider state on revisit. Empty content if none saved yet.
    "get_custom_patch")
        if [ -f "$CUSTOM_PATCH_FILE" ]; then
            CONTENT=$(base64 "$CUSTOM_PATCH_FILE" 2>/dev/null | tr -d '\n')
        else
            CONTENT=""
        fi
        printf '{"status":"success","content":"%s"}\n' "$CONTENT"
        ;;

    # -----------------------------------------------------------------------
    # Boot-time silent re-apply of the saved custom profile (service.sh only —
    # not exposed as a UI action). No snapshot: this replays an already-applied
    # state after customize.sh reset the overlay to stock, it isn't a new edit.
    "reapply_custom")
        CONFIG_FILE=$(find_wifi_config)
        if [ -z "$CONFIG_FILE" ] || [ ! -f "$CUSTOM_PATCH_FILE" ]; then
            log_json "error" "Nothing to reapply."
            exit 1
        fi
        apply_patch "$CONFIG_FILE" "$CUSTOM_PATCH_FILE" >/dev/null
        sync
        sync_description
        log_json "success" "Custom profile re-applied."
        ;;

    # -----------------------------------------------------------------------
    "get_mode")
        if [ -f "$MODE_FILE" ]; then
            # Sanitize: only accept the three known values; default to stock otherwise
            RAW_MODE=$(cat "$MODE_FILE" 2>/dev/null | tr -d '[:space:]')
            case "$RAW_MODE" in
                perf|balanced|stock|custom) MODE_VAL="$RAW_MODE" ;;
                *)                          MODE_VAL="stock" ;;
            esac
            printf '{"mode":"%s"}\n' "$MODE_VAL"
        else
            printf '{"mode":"stock"}\n'
        fi
        ;;

    # -----------------------------------------------------------------------
    "get_debug_info_json")
        # Same as get_debug_info but base64-encoded inside JSON so it
        # travels safely through runAction() without buffer truncation.
        DEBUG_OUT=$(
            printf '=== Chip identification ===\n'
            DEVICE_PATH="${WLAN_SYS}/device"
            for pci_dev in /sys/bus/pci/devices/*/; do
                [ -f "${pci_dev}class" ] || continue
                cls=$(cat "${pci_dev}class" 2>/dev/null)
                case "$cls" in
                    0x028000|0x028900|0x020000)
                        printf 'pci vendor:device : %s:%s\n' \
                            "$(cat "${pci_dev}vendor" 2>/dev/null)" \
                            "$(cat "${pci_dev}device" 2>/dev/null)"
                        break ;;
                esac
            done
            for mmc_dev in /sys/bus/sdio/devices/*/ /sys/bus/mmc/devices/mmc*/*/; do
                [ -f "${mmc_dev}modalias" ] && \
                    printf 'sdio modalias     : %s\n' "$(cat "${mmc_dev}modalias" 2>/dev/null)" && break
            done
            for dt_compat in \
                "${DEVICE_PATH}/of_node/compatible" \
                "${DEVICE_PATH}/../of_node/compatible" \
                "/sys/firmware/devicetree/base/soc/wifi/compatible"; do
                [ -f "$dt_compat" ] && \
                    printf 'dt compatible     : %s\n' "$(cat "$dt_compat" 2>/dev/null | tr '\0' ',')" && break
            done
            [ -f "${DEVICE_PATH}/uevent" ] && \
                printf 'uevent:\n' && \
                cat "${DEVICE_PATH}/uevent" 2>/dev/null | head -8 | sed 's/^/  /'

            printf '\n=== SoC identity ===\n'
            printf 'soc_id   : %s\n' "$(cat /sys/devices/soc0/soc_id  2>/dev/null || echo 'unknown')"
            printf 'machine  : %s\n' "$(cat /sys/devices/soc0/machine 2>/dev/null || echo 'unknown')"
            printf 'family   : %s\n' "$(cat /sys/devices/soc0/family  2>/dev/null || echo 'unknown')"

            printf '\n=== Driver sysfs ===\n'
            printf 'driver symlink : %s\n' "$(readlink "${WLAN_SYS}/device/driver" 2>/dev/null || echo 'not found')"
            printf 'module symlink : %s\n' "$(readlink "${WLAN_SYS}/device/driver/module" 2>/dev/null || echo 'not found')"
            printf 'subsystem      : %s\n' "$(basename "$(readlink "${WLAN_SYS}/device/subsystem" 2>/dev/null)" 2>/dev/null || echo 'not found')"
            printf 'detect_result  : %s\n' "$(detect_driver_type)"

            printf '\n=== BDF / firmware ===\n'
            for fw_dir in /vendor/firmware/wlan/qca_cld /vendor/firmware/wlan /firmware/wlan; do
                [ -d "$fw_dir" ] && ls "$fw_dir" 2>/dev/null | head -10 | sed "s|^|  ${fw_dir}/|" && break
            done

            printf '\n=== wpa_supplicant sockets ===\n'
            for WPA_SOCK in \
                "/data/vendor/wifi/wpa/sockets/wlan0" \
                "/data/vendor/wifi/wpa/wlan0" \
                "/data/vendor/wifi/wpa_supplicant/sockets/wlan0" \
                "/data/vendor/wifi/wpa_supplicant/wlan0" \
                "/data/misc/wifi/sockets/wlan0" \
                "/var/run/wpa_supplicant/wlan0"; do
                if [ -S "$WPA_SOCK" ] || [ -e "$WPA_SOCK" ]; then
                    printf 'FOUND  : %s\n' "$WPA_SOCK"
                else
                    printf 'absent : %s\n' "$WPA_SOCK"
                fi
            done

            printf '\n=== wpa_cli signal_poll ===\n'
            if command -v wpa_cli >/dev/null 2>&1; then
                for WPA_SOCK in \
                    "/data/vendor/wifi/wpa/sockets/wlan0" \
                    "/data/vendor/wifi/wpa/wlan0" \
                    "/data/vendor/wifi/wpa_supplicant/sockets/wlan0" \
                    "/data/vendor/wifi/wpa_supplicant/wlan0" \
                    "/data/misc/wifi/sockets/wlan0"; do
                    if [ -S "$WPA_SOCK" ] || [ -e "$WPA_SOCK" ]; then
                        WPA_DIR=$(dirname "$WPA_SOCK")
                        wpa_cli -i "$WLAN_DEV" -p "$WPA_DIR" signal_poll 2>&1 | head -6
                        break
                    fi
                done
            else
                printf 'wpa_cli not available on this ROM\n'
            fi

            printf '\n=== /proc/net/wireless ===\n'
            cat /proc/net/wireless 2>/dev/null || printf 'not available\n'

            printf '\n=== iw dev wlan0 link ===\n'
            iw dev "$WLAN_DEV" link 2>/dev/null || printf 'iw not available or not connected\n'

            printf '\n=== current connection ===\n'
            # Try cmd wifi status first (Android 11+, no leading whitespace issues)
            WIFI_LINE=""
            if command -v cmd >/dev/null 2>&1; then
                WIFI_LINE=$(cmd wifi status 2>/dev/null \
                    | grep -m1 "WifiInfo:" | sed 's/^[[:space:]]*//')
            fi
            # Fallback: dumpsys wifi (mWifiInfo may have leading whitespace)
            if [ -z "$WIFI_LINE" ] && command -v dumpsys >/dev/null 2>&1; then
                WIFI_LINE=$(dumpsys wifi 2>/dev/null \
                    | grep -m1 "mWifiInfo\|WifiInfo" \
                    | sed 's/^[[:space:]]*//')
            fi
            if [ -n "$WIFI_LINE" ]; then
                printf '%s\n' \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'SSID: "[^"]*"'          | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'BSSID: [^,]*'           | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'RSSI: -\{0,1\}[0-9]*'   | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'Link speed: [0-9]*Mbps' | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'Frequency: [0-9]*MHz'   | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'Wi-Fi standard: [^,]*'  | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'IP: [^,]*'              | head -1)" \
                    "$(printf '%s' "$WIFI_LINE" | grep -o 'MAC: [^,]*'             | head -1)" \
                    | grep -v '^$'
            else
                printf 'not connected or dumpsys unavailable\n'
            fi
        )
        ENCODED=$(printf '%s' "$DEBUG_OUT" | base64 2>/dev/null | tr -d '\n')
        printf '{"status":"success","content":"%s"}\n' "$ENCODED"
        ;;

    # -----------------------------------------------------------------------
    *)
        log_json "error" "Unknown action: $1"
        exit 1
        ;;
esac
