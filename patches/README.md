# Patch Directory Structure

Patches are plain key=value files (one param per line) that the module applies
on top of your device's stock Wi-Fi config (WCNSS_qcom_cfg.ini or equivalent).

## Resolution Order (most specific wins)

```
patches/devices/<ro.product.device>/   ← exact device codename  (e.g. sweet, miatoll)
patches/soc/<ro.board.platform>/       ← SoC platform name      (e.g. sm7150, sm8250)
patches/generic_qcom/                  ← fallback for any Qualcomm device
```

The module picks the **most specific** match automatically during install.

## Patch File Format

Each profile directory must contain:
- `perf.patch`     — parameters applied in Performance mode
- `balanced.patch` — parameters applied in Balanced mode

### Syntax

```ini
# Lines starting with # are comments — ignored
# Blank lines are ignored

KEY=VALUE

# Example:
gEnableBmps=0
TxPower2g=17
```

- Keys are case-sensitive and must match the INI key exactly.
- The module will UPDATE the key if it already exists (including commented-out lines).
- If the key is missing entirely it will be APPENDED to the config.
- Stock mode always restores from the original backup — no stock.patch needed.

## Adding a New Device

1. Find your device codename:
   ```sh
   adb shell getprop ro.product.device
   ```
2. Find your SoC platform:
   ```sh
   adb shell getprop ro.board.platform
   ```
3. Create `patches/devices/<codename>/perf.patch` and `balanced.patch`
   — or —
   Create `patches/soc/<platform>/perf.patch` and `balanced.patch`
   if you want it to apply to all devices on that SoC.

## Existing Profiles

| Path                         | Covers                                      |
|------------------------------|---------------------------------------------|
| `devices/sweet/`             | Redmi Note 10 Pro (sweet)                   |
| `devices/mojito/`            | Redmi Note 10 / sunny (alias supported)     |
| `devices/ginkgo/`            | Redmi Note 8 / willow (alias supported)     |
| `devices/miatoll/`           | Redmi 9 / Note 9 4G family (aliases supported) |
| `devices/gauguin/`           | Xiaomi 10X 5G / Note 9 Pro 5G (alias supported) |
| `devices/venus/`             | Xiaomi Mi 11                               |
| `devices/cupid/`             | Xiaomi 12                                  |
| `soc/sm7150/`                | Snapdragon 730 / 730G / 732G                |
| `soc/sm6150/`                | Snapdragon 675 / 710 / 712                  |
| `soc/sm6125/`                | Snapdragon 665 (WCN3980 chipset)            |
| `soc/sm7125/`                | Snapdragon 7125 / 720G                      |
| `soc/sm7225/`                | Snapdragon 7225 / 750G                      |
| `soc/sm8150/`                | Snapdragon 855 / 855+                       |
| `soc/sm8250/`                | Snapdragon 865 / 865+                       |
| `soc/sm6225/`                | Snapdragon 6225 / SDM680                    |
| `soc/sm6350/`                | Snapdragon 6350                             |
| `soc/sm6375/`                | Snapdragon 6375                             |
| `soc/sm7325/`                | Snapdragon 7325 family                      |
| `soc/sm8350/`                | Snapdragon 888 family                       |
| `soc/sm8450/`                | Snapdragon 8 Gen 1 family                   |
| `soc/sm8550/`                | Snapdragon 8 Gen 2 family                   |
| `soc/sm8650/`                | Snapdragon 8 Gen 3 family                   |
| `soc/sm8750/`                | Snapdragon 8 Elite family                   |
| `generic_qcom/`              | Any Qualcomm device (safe conservative vals)|
