#!/usr/bin/env python3
"""Update the user-facing project versions for a tagged release."""

import json
import re
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
VERSION_PATTERN = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")


def fail(message: str) -> None:
    raise SystemExit(message)


def main() -> None:
    if len(sys.argv) != 2 or not VERSION_PATTERN.fullmatch(sys.argv[1]):
        fail("usage: update-release-version.py <major.minor.patch>")

    version = sys.argv[1]
    module_path = ROOT / "module.prop"
    module = module_path.read_text()
    current_version = re.search(r"(?m)^version=v?(\d+\.\d+\.\d+)$", module)
    current_code = re.search(r"(?m)^versionCode=(\d+)$", module)
    if current_version is None or current_code is None:
        fail("module.prop must contain version and versionCode fields")

    requested = tuple(map(int, version.split(".")))
    current = tuple(map(int, current_version.group(1).split(".")))
    if requested <= current:
        fail(f"release version {version} must be greater than {current_version.group(1)}")

    readme_path = ROOT / "README.md"
    readme = readme_path.read_text()
    readme, changed = re.subn(
        r"(?<=version-)v?\d+\.\d+\.\d+(?=-blue\?style=flat-square)",
        f"v{version}",
        readme,
        count=1,
    )
    if changed != 1:
        fail("could not find the README version badge")

    version_code = int(current_code.group(1)) + 1
    module = re.sub(r"(?m)^version=v?\d+\.\d+\.\d+$", f"version=v{version}", module)
    module = re.sub(r"(?m)^versionCode=\d+$", f"versionCode={version_code}", module)
    module_path.write_text(module)

    update_path = ROOT / "update.json"
    update = json.loads(update_path.read_text())
    update["version"] = f"v{version}"
    update["versionCode"] = version_code
    update["zipUrl"] = (
        "https://github.com/sms1sis/WiFi-Config-Tuner/releases/download/"
        f"v{version}/WiFi-Config-Tuner.zip"
    )
    update_path.write_text(json.dumps(update, indent=2) + "\n")
    readme_path.write_text(readme)

    # Keep the Rust crate in step with the module. Cargo.lock is edited too,
    # because CI builds with --locked and would otherwise fail on a mismatch.
    manifest_path = ROOT / "rust" / "Cargo.toml"
    manifest, changed = re.subn(
        r'(?m)^version = "\d+\.\d+\.\d+"$', f'version = "{version}"', manifest_path.read_text(), count=1
    )
    if changed != 1:
        fail("could not find the version in rust/Cargo.toml")
    lock_path = ROOT / "rust" / "Cargo.lock"
    lock, changed = re.subn(
        r'(name = "wifi-config-tuner"\nversion = )"\d+\.\d+\.\d+"', rf'\1"{version}"', lock_path.read_text(), count=1
    )
    if changed != 1:
        fail("could not find wifi-config-tuner in rust/Cargo.lock")
    manifest_path.write_text(manifest)
    lock_path.write_text(lock)


if __name__ == "__main__":
    main()
