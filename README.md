# WiFi Config Tuner

> **Generic Qualcomm Edition** — Rust-powered, patch-based Wi-Fi tuning for Qualcomm Android devices, managed through a clean WebUI inside your root manager.

<p align="center">
  <img src="https://img.shields.io/badge/version-v7.5.0-blue?style=flat-square"/>
  <img src="https://img.shields.io/badge/platform-Qualcomm-red?style=flat-square"/>
  <img src="https://img.shields.io/badge/root-Universal-orange?style=flat-square"/>
  <img src="https://img.shields.io/badge/license-GPL--3.0-green?style=flat-square"/>
</p>

---

## Screenshots

<p align="center">
  <img src="screenshots/image1.png" width="23%" />
  <img src="screenshots/image2.png" width="23%" />
  <img src="screenshots/image3.png" width="23%" />
  <img src="screenshots/image4.png" width="23%" />
</p>

---

## What It Does

This root module lets you tune your device's Wi-Fi driver configuration between four profiles without touching system partitions:

| Profile | Effect |
|---|---|
| **Performance** | Disables power-saving, maximises TX power, disables roam scanning |
| **Balanced** | Moderate power-saving, reduced TX power, roam scanning enabled |
| **Custom** | Pick individual parameters yourself via sliders/switches — everything you don't touch is left as-is |
| **Stock** | Restores the original unmodified config from backup |

Every mode change is checkpointed automatically in **Snapshot History**, so you can always roll back — see [Snapshot History & Rollback](#snapshot-history--rollback) below.

All changes are **systemless** — the module overlays your vendor Wi-Fi config at install time and writes patches on top at runtime. Removing the module removes the overlay; snapshots and saved state stay in `/data/adb/wcs/` until you delete that folder. (A config found only under `/data` can't be overlaid and is edited in place, so switch to **Stock** before removing the module.)

---

## Most-Used Tuning

| Tuning area | What the module changes |
|---|---|
| **Channel bonding** | Enables 40 MHz bonding on 2.4 GHz and 5 GHz where the selected patch supports it, using keys such as `gChannelBondingMode24GHz` and `gChannelBondingMode5GHz`. |
| **TX power / regional cap tuning** | Raises or removes driver-level 2.4 GHz and 5 GHz TX-power limits (`TxPower2g`, `TxPower5g`) or chipset-wide caps (`gTxPowerCap`) where supported by the selected profile. Any changes beyond local regulatory limits are made at the user's own risk; the module and its maintainers are not responsible for how the tuned configuration is used. |
| **Power saving** | Disables BMPS, IMPS and idle inactivity limits in Performance mode; Balanced mode restores the moderate power-saving defaults. |
| **Roaming and scanning** | Disables or reduces background roam scanning in Performance mode and tunes scan/rescan thresholds on supported patches. |
| **QoS and traffic handling** | Enables WMM and AMPDUPS where supported, tunes MCS/aggregation values, and adjusts multicast/broadcast filtering to reduce latency or packet loss. |
| **Per-key custom tuning** | The Custom Profile Builder lets you enable only the TX-power, bonding, power-saving, inactivity or roaming keys you want; untouched settings remain as-is. |

The exact keys applied depend on the matched device or SoC profile. Unsupported keys are left out or replaced by the nearest compatible setting for that driver, while **Stock** restores the original backup unchanged.

---

## Requirements

- Android device with a **Qualcomm Wi-Fi chipset** (WCN36xx / WCN39xx / QCA family)
- A root solution with WebUI support (KernelSU, KernelSU-Next, APatch, Magisk, etc.)
- Root access
- **KernelSU 3.0 or newer:** install a [metamodule](https://kernelsu.org/guide/metamodule.html) such as `meta-overlayfs` first. Without one, the module's `system/` files are not mounted and profile changes never reach the real Wi-Fi config.

---

## Installation

1. Download the latest `WiFi-Config-Tuner.zip` from [Releases](https://github.com/sms1sis/WiFi-Config-Tuner/releases).
2. Flash via your root manager's **Modules → Install from storage**.
3. During install the module will:
   - Detect your device codename and SoC platform automatically.
   - Select the most specific patch profile available (see [Patch Resolution](#patch-resolution) below).
   - Import your stock `WCNSS_qcom_cfg.ini` into the module overlay.
   - Prompt you to pick an initial profile with the **Volume buttons** — Volume Down cycles Stock → Balanced → Performance, Volume Up confirms. No input for 15s leaves it at Stock; you can always change it later from the app. Skipped automatically on headless flashes (fastboot/ADB sideload, or a manager that doesn't forward key events to the install shell) — install proceeds at Stock without waiting.
   - On an **update**, keep your saved profile without asking, and carry over the stock backup.
4. Reboot once after flashing.
5. Open **your root manager → Modules → WiFi Config Tuner → Open WebUI**.

> **No reboot needed** to switch profiles on devices with a modular (loadable) Wi-Fi driver — the driver is reloaded automatically. Devices with a built-in (kernel-compiled) driver will prompt you to reboot.

> The module card in your root manager's Modules list shows the currently active profile (e.g. `... [⚡ Performance]`) appended to the description — no need to open the WebUI just to check what's applied. It updates whenever you change profiles, and re-syncs on every boot.

### Updates, fresh installs and ROM updates

- **Updating** keeps your saved profile.
- **A fresh install** (after removing the module) forgets the saved and custom profiles. Snapshots are kept.
- **After a ROM update** the installer warns you. Remove the module, reboot and install it again so it picks up the new stock config.

### Upgrading from WiFi Config Switcher (pre-v7.0.0)

v7.0.0 renames the module's internal id (`wifi_config_switcher` → `wifi_config_tuner`) along with the display name. Because root solutions key a module's install directory off its id, **this does not upgrade in place** — flashing v7.0.0 installs it as a second, separate module alongside your existing one.

To move over cleanly:
1. Flash `WiFi-Config-Tuner.zip` as normal.
2. In your root manager → Modules, **remove the old "WiFi Config Switcher" entry**.
3. Reboot.

Your saved profile (`perf`/`balanced`/`custom`/`stock`) is preserved automatically — it's stored in `/data/adb/wcs/`, which lives outside either module's directory and isn't touched by this rename.

---

## Packaging

### Build a dev test ZIP (Linux host; 64-bit and 32-bit ARM Android)

The module ships two Rust binaries, `arm64-v8a` and `armeabi-v7a`; the
installer keeps whichever one runs on the device. Install Rust and the Android
NDK first. These commands find the newest versioned NDK directory installed
under `ANDROID_HOME/ndk`; run them from the project root.

Fish:

```fish
set -q ANDROID_HOME; or set -x ANDROID_HOME "$HOME/Android/Sdk"
set -x ANDROID_NDK_HOME (find "$ANDROID_HOME/ndk" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)
set -x ANDROID_API_LEVEL 24
set -x NDK_BIN "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"

rustup target add aarch64-linux-android armv7-linux-androideabi
set -x CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER "$NDK_BIN/aarch64-linux-android$ANDROID_API_LEVEL-clang"
set -x CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER "$NDK_BIN/armv7a-linux-androideabi$ANDROID_API_LEVEL-clang"
```

Bash or Zsh:

```sh
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export ANDROID_NDK_HOME="$(find "$ANDROID_HOME/ndk" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
export ANDROID_API_LEVEL=24
export NDK_BIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"

rustup target add aarch64-linux-android armv7-linux-androideabi
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK_BIN/aarch64-linux-android${ANDROID_API_LEVEL}-clang"
export CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER="$NDK_BIN/armv7a-linux-androideabi${ANDROID_API_LEVEL}-clang"
```

(The NDK's 32-bit compiler wrapper is named `armv7a-...`, while the Rust target
is `armv7-...`.) In either shell, confirm the linkers exist, then run:

```sh
test -x "$CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
test -x "$CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER"

# Run the host-side unit tests, then cross-compile both Android executables.
cargo test --manifest-path rust/Cargo.toml
cargo build --manifest-path rust/Cargo.toml --release --target aarch64-linux-android
cargo build --manifest-path rust/Cargo.toml --release --target armv7-linux-androideabi

# Assemble only module files (and verify each binary's architecture) into a ZIP.
sh scripts/package-release.sh \
    rust/target/aarch64-linux-android/release/wct-backend \
    rust/target/armv7-linux-androideabi/release/wct-backend \
    WiFi-Config-Tuner.zip
```

### Rust backend

The WebUI calls a Rust `wct-backend` executable for profile application,
configuration editing and restore, snapshots, driver detection and reload,
stats, custom profiles, and diagnostics. The WebView and boot hook call it
directly; there is no shell backend or fallback. The executable must be present in
the module root.

The UI itself remains HTML/CSS/JavaScript in the root manager's WebView.
Installer and boot hooks remain small shell entry points because root managers
invoke those scripts directly; their backend operations are handled by Rust.

Run the Rust unit tests on a development machine with:

```sh
cargo test --manifest-path rust/Cargo.toml
```

Check the single-file WebUI JavaScript without a browser:

```sh
node scripts/check-webui.mjs
```

CI runs both checks on every push and pull request.

The build commands above cross-compile `wct-backend` for both ABIs and package
them under `bin/<abi>/`; `customize.sh` installs the one that runs on the device
as `wct-backend` in the module root. Install/boot scripts remain thin shell
integration points because root managers invoke those hooks directly.

### Publishing a release

After merging to `main`, run **Actions → Release → Run workflow** on the
`main` branch and enter the new `major.minor.patch` version without a `v`
prefix. The workflow increments `versionCode`, updates `module.prop`,
`update.json`, and the README badge, runs tests, cross-compiles the Android
backend for both 64-bit (arm64-v8a) and 32-bit (armeabi-v7a) ARM, and creates a ZIP containing only the module runtime files. It then
commits the version bump, tags the release, and attaches the ZIP and its
SHA-256 checksum to the GitHub release. The requested version must be newer
than the current version, and `changelog.md` must already contain a `## v<version>` entry; the workflow requires permission to push to `main`
and create tags/releases.

---

## WebUI

The WebUI is accessible directly from your root manager and shows:

- **Active mode badge** — current profile (Performance / Balanced / Custom / Stock)
- **Driver pill** — detected driver type (`Modular · qca_cld3_wlan` or `Built-in · wlan`) with colour coding
- **Patch profile card** — which patch is active and how it was matched (device / SoC / generic fallback)
- **Live stats** — Signal (dBm), Link speed (Mbps), Frequency (MHz), SSID; shows `--` when not connected
- Stats polling runs only while the Dashboard is selected and the WebView is visible; overlapping root queries are skipped.
- **Reboot banner** — shown after a config change on a built-in driver
- **Edge-to-edge layout** — on managers that support `insets.css`
- **Snapshot History** — timestamped rollback points on the Tools page, see below
- **Custom Profile Builder** — guided parameter editor on the Tools page, see below
- **Config Editor, Validation & Diff** — raw `WCNSS_qcom_cfg.ini` editor with search/replace, syntax/safety validation, and an **Active Changes vs Stock** diff view on the Config page
- **Log box** — timestamped, colour-coded log of every action taken

---

## Snapshot History & Rollback

The Tools page keeps a rolling history of your `WCNSS_qcom_cfg.ini`, so tuning is never a one-way door:

- **Automatic checkpoints** — a snapshot is saved before every real mode change (Perf/Balanced/Stock), before every Custom Profile apply, and before raw Config editor saves.
- **Manual checkpoints** — tap **Save** with an optional label before hand-editing the raw config.
- Each entry shows its mode, a relative timestamp, and size; **Restore** and **Delete** are one tap each.
- Restoring a snapshot restores the config, the active mode, and the saved Custom Profile together. It first saves a safety snapshot of the state you're restoring *from* — a rollback is always itself undoable.
- History is capped at **20 entries**; the oldest is pruned automatically once the cap is hit.
- Stored in `/data/adb/wcs/snapshots/`, outside the module directory, so it survives module updates and reflashes.

---

## Custom Profile Builder

A guided alternative to hand-editing the raw `.ini` for people who just want to tune one or two values, available on its own **Tools** tab (between Dashboard and Config):

- Exposes 13 known parameters: `gEnableBmps`, `gEnableImps`, `gDataInactivityTimeout`, `gOptimizedPowerManagement`, `gEnableModulatedDTIM`, `gTxPowerCap`, `TxPower2g`, `TxPower5g`, `gChannelBondingMode24GHz`, `WmmIsEnabled`, `McastBcastFilter`, `FastRoamEnabled`, `gRoamScanOffloadEnabled`.
- Each has its own **include** switch — only the parameters you turn on are written to the config; settings managed by any profile otherwise return to stock. Manual edits to other keys are kept.
- Selections persist in `/data/adb/wcs/custom.patch` and are **re-applied automatically on boot**, the same as Perf/Balanced.
- Apply from the Dashboard's 4th profile button (**Custom**, jumps straight to the Tools tab) or directly from the Tools tab.

---

## Patch Resolution

At install time `customize.sh` reads your device properties and walks this priority chain, picking the **most specific** match:

```
patches/devices/<ro.product.device>/    ← 1st — exact device codename
       ↓ (alias map: sunny→mojito, sweet_k→sweet, willow→ginkgo, … — see device_aliases.txt)
patches/soc/<ro.board.platform>/        ← 2nd — SoC platform family
       ↓
patches/generic_qcom/                   ← 3rd — safe fallback for any Qualcomm device
```

The Rust installer action resolves and writes the selected path to `patch_dir.txt` and `patch_source.txt`, so the runtime backend does not repeat `getprop` lookups. The device-alias map lives in `device_aliases.txt` and is shared by install-time and runtime Rust resolution.

### Included Patch Profiles

| Path | Covers |
|---|---|
| `patches/devices/sweet/` | Redmi Note 10 Pro (sweet) |
| `patches/devices/mojito/` | Redmi Note 10 / sunny (alias supported) |
| `patches/devices/ginkgo/` | Redmi Note 8 / willow (alias supported) |
| `patches/devices/miatoll/` | Redmi 9 / Redmi Note 9 4G family |
| `patches/devices/gauguin/` | Xiaomi 10X 5G / Redmi Note 9 Pro 5G family |
| `patches/devices/venus/` | Xiaomi Mi 11 |
| `patches/devices/cupid/` | Xiaomi 12 |
| `patches/soc/sm7150/` | Snapdragon 730 / 730G / 732G |
| `patches/soc/sm6150/` | Snapdragon 675 / 710 / 712 |
| `patches/soc/sm6125/` | Snapdragon 665 — WCN3980 chipset |
| `patches/soc/sm7125/` | Snapdragon 7125 / 720G |
| `patches/soc/sm7225/` | Snapdragon 7225 / 750G |
| `patches/soc/sm8150/` | Snapdragon 855 / 855+ |
| `patches/soc/sm8250/` | Snapdragon 865 / 865+ |
| `patches/soc/sm6225/` | Snapdragon 6225 / SDM680 |
| `patches/soc/sm6350/` | Snapdragon 6350 |
| `patches/soc/sm6375/` | Snapdragon 6375 |
| `patches/soc/sm7325/` | Snapdragon 7325 / 778G-class family |
| `patches/soc/sm8350/` | Snapdragon 888 family |
| `patches/soc/sm8450/` | Snapdragon 8 Gen 1 family |
| `patches/soc/sm8550/` | Snapdragon 8 Gen 2 family |
| `patches/soc/sm8650/` | Snapdragon 8 Gen 3 family |
| `patches/soc/sm8750/` | Snapdragon 8 Elite family |
| `patches/generic_qcom/` | Any Qualcomm device — conservative safe values |

---

## Adding a New Device

You don't need to touch any shell scripts. Just add two text files.

**Step 1 — Find your identifiers**
```sh
adb shell getprop ro.product.device    # e.g.  miatoll
adb shell getprop ro.board.platform   # e.g.  trinket
```

**Step 2 — Create a device patch** (most specific, recommended)
```sh
mkdir patches/devices/miatoll/
```

`patches/devices/miatoll/perf.patch`:
```ini
# Redmi Note 10S (miatoll) — Performance Profile
# SoC: Helio G95 — uses different param names if non-Qualcomm Wi-Fi
gEnableBmps=0
gEnableImps=0
gDataInactivityTimeout=0
TxPower2g=16
TxPower5g=15
gRoamScanOffloadEnabled=0
```

`patches/devices/miatoll/balanced.patch`:
```ini
# Redmi Note 10S (miatoll) — Balanced Profile
gEnableBmps=1
gEnableImps=1
gDataInactivityTimeout=200
TxPower2g=13
TxPower5g=13
gRoamScanOffloadEnabled=1
```

**Step 3 — Or create a SoC-level patch** (covers all devices on that platform)
```sh
mkdir patches/soc/trinket/
# add perf.patch and balanced.patch as above
```

**Step 4 — Submit a pull request** 🎉

### Patch File Format

```ini
# Lines beginning with # are comments — ignored at runtime
# Blank lines are ignored

KEY=VALUE

# The key must match the WCNSS_qcom_cfg.ini key exactly (case-sensitive).
# Existing keys (including commented-out ones) are updated in place.
# Missing keys are appended before the config's END marker (or at end-of-file
# if there is no END marker).
# No stock.patch is needed — Stock mode always restores from the .bak backup.
```

---

## Driver Types

The module auto-detects which kind of Wi-Fi driver your kernel uses and adjusts its behaviour accordingly.

| Driver Type | Detection | Behaviour after config change |
|---|---|---|
| **Modular** (loadable `.ko`) | Found in `/proc/modules` or `/sys/module/` | Driver is unbound → rebound automatically. No reboot needed. |
| **Built-in** (compiled into kernel) | Subsystem is `platform`/`soc`, no `/proc/modules` entry | Config is written. WebUI shows a **Reboot Required** banner. |
| **Unknown** | Detection inconclusive | Config is written. Reload is skipped to avoid instability. Manual reboot advised. |

Detection uses seven layered checks in order (blocklist for platform-glue drivers → `/module` symlink → `/proc/config.gz` → `/sys/module/.../sections` → `/proc/modules` → known module names → subsystem bus type → `lsmod`) to maximise accuracy across different kernel configurations.

---

## File Structure

```
WiFi-Config-Tuner/
├── wct-backend             ← Rust runtime backend (installed from bin/arm64-v8a or bin/armeabi-v7a in the ZIP)
├── customize.sh            ← Root-manager installer hook; delegates setup to Rust
├── service.sh              ← Re-applies the saved profile on every boot
├── module.prop              ← Module metadata
├── module.yaml              ← KernelSU Modules listing metadata
├── update.json              ← OTA update descriptor
├── chip_map.tsv             ← SoC ID → Wi-Fi chip name lookup table (contributor-editable data file)
├── device_aliases.txt       ← Device codename → alias map, shared by install and runtime Rust resolution
├── webroot/
│   └── index.html          ← Full WebUI (single-file, no external dependencies at runtime)
├── scripts/
│   ├── check-webui.mjs          ← Browser-free WebUI JavaScript syntax check
│   ├── package-release.sh       ← Builds the module ZIP (both ABIs)
│   └── update-release-version.py ← Release version bump
├── rust/
│   ├── Cargo.toml          ← Rust CLI crate
│   └── src/                ← Backend action implementation
└── patches/
    ├── README.md           ← Contributor guide for patch files
    ├── devices/
    │   ├── sweet/          ← Redmi Note 10 Pro
    │   │   ├── perf.patch
    │   │   └── balanced.patch
    │   ├── mojito/         ← Redmi Note 10 / sunny
    │   │   ├── perf.patch
    │   │   └── balanced.patch
    │   └── ginkgo/         ← Redmi Note 8 / willow
    │       ├── perf.patch
    │       └── balanced.patch
    ├── soc/
    │   ├── sm7150/         ← Snapdragon 730G / 732G
    │   ├── sm6150/         ← Snapdragon 675 / 710 / 712
    │   ├── sm6125/         ← Snapdragon 665 (WCN3980 — no TxPower params)
    │   ├── sm8150/         ← Snapdragon 855 / 855+
    │   └── sm8250/         ← Snapdragon 865 / 865+
    └── generic_qcom/       ← Safe fallback for any Qualcomm device
```

---

## How It Works (Technical)

1. **Install (`customize.sh` + Rust `prepare_install`)** — The installer hook delegates device detection, patch resolution, and stock-config import to Rust. Rust writes `patch_dir.txt`, `patch_source.txt`, and `config_rel_path.txt`; the shell hook handles manager UI and the optional volume-button prompt.

2. **Runtime Actions (`wct-backend`)** — The WebUI and boot hook call the Rust CLI directly with the established action names. It implements profile apply, config editing, snapshots, driver detection/reload, stats, custom profiles, and diagnostics with the same JSON response contract.

3. **Mode and Custom Apply** — Rust first returns every profile-managed key to its stock value, so profiles never stack. It then applies `KEY=VALUE` patches, updates active or commented keys in place, inserts missing keys before `END` (or appends them), and records the selected mode. Custom patches contain only the parameters enabled in the WebUI; other config keys remain untouched.

4. **Snapshot History** — Rust manages timestamped copies under `/data/adb/wcs/snapshots/`, tracked in a TSV manifest, capped at 20 entries. Restore first snapshots the current state.

5. **Driver Reload** — Rust detects driver type and, for modular drivers, disables Wi-Fi via `svc`, unbinds/rebinds through sysfs, and re-enables Wi-Fi. Built-in drivers are not reloaded; the WebUI is told a reboot is required.

6. **Boot (`service.sh`)** — The root-manager boot hook invokes the Rust backend to re-apply the saved `perf`, `balanced`, or `custom` profile.

7. **WebUI** — HTML/JS remains in the manager's WebView and calls `wct-backend` through `window.ksu.exec()`. The root-manager bridge and UI presentation stay unchanged; backend actions are Rust.

---

## Troubleshooting

**"Config file not found"**
The module could not locate `WCNSS_qcom_cfg.ini` during install. Try manually finding it:
```sh
adb shell find /vendor /system -name "WCNSS_qcom_cfg.ini" 2>/dev/null
```
Then open a GitHub issue with your device codename and the path.

**"No patch directory found"**
No patch exists for your device or SoC and the `generic_qcom` folder is missing. Reinstall the module or add a patch file (see [Adding a New Device](#adding-a-new-device)).

**Profile applied but no effect**
On KernelSU 3.0 or newer, check that a metamodule is installed (see [Requirements](#requirements)). If the driver is built-in (the WebUI will say so), you must reboot after applying a profile. The config is written correctly — only the running driver needs a restart.

**WebUI shows "Root manager API not detected (Browser Mode)"**
You're opening `index.html` directly in a browser instead of through your root manager. Open it via Manager → Modules → WiFi Config Tuner → Open WebUI.

**I flashed the update and now see two modules**
Expected for the v7.0.0 rename — see [Upgrading](#upgrading-from-wifi-config-switcher-pre-v700) above.

---

## Contributing

Pull requests for new device/SoC patches are very welcome. Please:

- Include the device codename, SoC platform, and model name in a comment at the top of the patch file.
- Test both profiles on your device before submitting.
- Keep `generic_qcom` values conservative — they run on hardware you haven't tested.
- New SoC-ID → chip-name mappings (for `get_driver_info`/debug output) go in `chip_map.tsv`, not inline shell — see the comments at the top of that file.

---

## License

GPL-3.0 — see [LICENSE](LICENSE).

---

## Credits

- **sms1sis** — original author and maintainer
- The root solution teams (KernelSU, KernelSU-Next, APatch, Magisk) behind the shared WebUI exec API
