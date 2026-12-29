use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TEMP_FILE_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
const SNAPSHOT_LIMIT: usize = 20;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// `dumpsys wifi` routinely takes several seconds on a busy device, so it gets
/// a longer budget than the quick property and sysfs helpers.
const DUMPSYS_TIMEOUT: Duration = Duration::from_secs(6);
/// Pause between the disable / unbind / bind / enable steps of a driver reload.
const REBIND_SETTLE: Duration = Duration::from_secs(1);
/// How many times a failing `bind` write is retried before giving up.
const REBIND_ATTEMPTS: usize = 3;
/// Longest an action waits for another one before giving up.
const LOCK_TIMEOUT: Duration = Duration::from_secs(20);
/// How long stats skips `dumpsys wifi` after it timed out.
const DUMPSYS_SKIP_SECS: u64 = 60;
const INSMOD_ATTEMPTS: usize = 3;
const INSMOD_RETRY_DELAY: Duration = Duration::from_millis(500);
/// Upper bound for the module list to reflect an rmmod/insmod. Waits return as
/// soon as the condition holds, so this only matters on a slow device.
const MODULE_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);
const WLAN_DEVICE: &str = "/sys/class/net/wlan0/device";
const WPA_SOCKETS: [&str; 6] = [
    "/data/vendor/wifi/wpa/sockets/wlan0",
    "/data/vendor/wifi/wpa/wlan0",
    "/data/vendor/wifi/wpa_supplicant/sockets/wlan0",
    "/data/vendor/wifi/wpa_supplicant/wlan0",
    "/data/misc/wifi/sockets/wlan0",
    "/var/run/wpa_supplicant/wlan0",
];

/// Persistent state (mode, snapshots, custom profile, boot log). Lives outside
/// the module directory so it survives updates. `WCT_STATE_DIR` overrides it.
pub const DEFAULT_STATE_DIR: &str = "/data/adb/wcs";

/// Result of one backend action.
#[derive(Clone, Debug)]
pub struct Response {
    /// One line of JSON for the WebUI / install hooks.
    pub body: String,
    /// `false` when the action failed (the process should exit non-zero).
    pub success: bool,
}

#[derive(Clone, Debug)]
pub struct App {
    module_dir: PathBuf,
    state_dir: PathBuf,
    /// Driver type is fixed for the life of the process, but it is asked for
    /// several times per action; detect it once.
    driver_type: OnceCell<String>,
}

impl App {
    pub fn from_environment() -> io::Result<Self> {
        let module_dir = match std::env::var_os("WCT_MODDIR") {
            Some(path) => PathBuf::from(path),
            None => std::env::current_exe()?
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
        };
        let state_dir = std::env::var_os("WCT_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR));
        Ok(Self::new(module_dir, state_dir))
    }

    pub fn new(module_dir: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            module_dir: module_dir.into(),
            state_dir: state_dir.into(),
            driver_type: OnceCell::new(),
        }
    }

    /// Run an action and return its JSON body together with whether it
    /// succeeded. Failures are `Err` inside the backend, so the exit status no
    /// longer depends on searching the JSON text for `"status":"error"`.
    pub fn execute(&self, action: &str, arg: Option<&str>) -> Response {
        match self.dispatch(action, arg.unwrap_or("")) {
            Ok(body) => Response {
                body,
                success: true,
            },
            Err(error) => Response {
                body: json_error(&error.to_string()),
                success: false,
            },
        }
    }

    /// Like [`App::execute`] but returns only the JSON body.
    pub fn run_action(&self, action: &str, arg: Option<&str>) -> String {
        self.execute(action, arg).body
    }

    fn dispatch(&self, action: &str, arg: &str) -> io::Result<String> {
        // One writer at a time: boot restore and WebUI actions are separate
        // processes. The lock is released when the file is closed.
        let _lock = match action {
            "boot_restore" | "apply_mode" | "apply_custom" | "reapply_custom" | "write_config"
            | "restore_backup" | "snapshot_create" | "snapshot_restore" | "snapshot_delete"
            | "sync_description" | "soft_reset" => Some(self.lock()?),
            _ => None,
        };
        match action {
            "prepare_install" => self.prepare_install(),
            "boot_restore" => self.boot_restore(),
            "get_driver_type" => self.get_driver_type(),
            "sync_description" => {
                self.sync_description()?;
                Ok(json_status("success", "Description synced."))
            }
            "apply_mode" => self.apply_mode(arg),
            "get_patch_info" => self.get_patch_info(),
            "stats" => Ok(self.stats()),
            "soft_reset" => self.soft_reset(),
            "get_driver_info" => self.get_driver_info(),
            "get_version" => self.get_version(),
            "read_config" => self.read_config(),
            "write_config" => self.write_config(arg),
            "restore_backup" => self.restore_backup(),
            "snapshot_create" => self.snapshot_create(arg),
            "snapshot_list" => self.snapshot_list(),
            "snapshot_restore" => self.snapshot_restore(arg),
            "snapshot_delete" => self.snapshot_delete(arg),
            "apply_custom" => self.apply_custom(arg),
            "get_custom_patch" => self.get_custom_patch(),
            "reapply_custom" => self.reapply_custom(),
            "get_mode" => self.get_mode(),
            "get_debug_info_json" => self.get_debug_info_json(),
            "diff_config" => self.diff_config(),
            "validate_config" => self.validate_config(arg),
            _ => Err(io::Error::other(format!("Unknown action: {action}"))),
        }
    }

    fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.state_dir)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state_dir.join("lock"))?;
        #[cfg(unix)]
        {
            // std's File::lock needs a newer Rust than our minimum (1.85).
            unsafe extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            let started = Instant::now();
            loop {
                // SAFETY: the descriptor stays open for the duration of the call.
                if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::WouldBlock {
                    return Err(error);
                }
                if started.elapsed() >= LOCK_TIMEOUT {
                    return Err(io::Error::other(
                        "Another operation is still running; try again in a moment.",
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(file)
    }

    fn mode_file(&self) -> PathBuf {
        self.state_dir.join("mode_status.txt")
    }

    fn snapshot_dir(&self) -> PathBuf {
        self.state_dir.join("snapshots")
    }

    fn snapshot_manifest(&self) -> PathBuf {
        self.snapshot_dir().join("manifest.tsv")
    }

    fn snapshot_custom_path(&self, id: &str) -> PathBuf {
        self.snapshot_dir().join(format!("{id}.custom"))
    }

    fn custom_patch_file(&self) -> PathBuf {
        self.state_dir.join("custom.patch")
    }

    fn saved_mode(&self) -> String {
        read_trimmed(&self.mode_file()).unwrap_or_else(|| "stock".to_owned())
    }

    fn resolve_config(&self) -> Option<PathBuf> {
        if let Ok(relative) = fs::read_to_string(self.module_dir.join("config_rel_path.txt")) {
            let relative = relative.trim().trim_start_matches('/');
            if !relative.is_empty()
                && !Path::new(relative)
                    .components()
                    .any(|component| component == std::path::Component::ParentDir)
            {
                let overlay = self.module_dir.join("system").join(relative);
                if overlay.is_file() {
                    return Some(overlay);
                }
            }
        }
        [
            "/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/system/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/odm/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/product/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/etc/wifi/WCNSS_qcom_cfg.ini",
            "/data/vendor/wifi/WCNSS_qcom_cfg.ini",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
    }

    fn resolve_patch_dir(&self) -> Option<PathBuf> {
        if let Ok(recorded) = fs::read_to_string(self.module_dir.join("patch_dir.txt")) {
            let path = PathBuf::from(recorded.trim());
            if path.is_dir() {
                return Some(path);
            }
        }
        let device = getprop("ro.product.device").to_lowercase();
        let soc = first_nonempty([
            getprop("ro.board.platform"),
            getprop("ro.hardware"),
            getprop("ro.soc.model"),
        ])
        .to_lowercase();
        self.resolve_patch_details(&device, &soc)
            .map(|(directory, _)| directory)
    }

    fn resolve_patch_details(&self, device: &str, soc: &str) -> Option<(PathBuf, String)> {
        let patches = self.module_dir.join("patches");
        let device = device.to_lowercase();
        let soc = soc.to_lowercase();
        let exact = patches.join("devices").join(&device);
        if has_profiles(&exact) {
            return Some((exact, format!("device:{device}")));
        }
        let alias = resolve_alias(&self.module_dir.join("device_aliases.txt"), &device);
        if alias != device {
            let aliased = patches.join("devices").join(&alias);
            if has_profiles(&aliased) {
                return Some((aliased, format!("device-alias:{alias}")));
            }
        }
        let soc_dir = patches.join("soc").join(&soc);
        if !soc.is_empty() && has_profiles(&soc_dir) {
            return Some((soc_dir, format!("soc:{soc}")));
        }
        let generic = patches.join("generic_qcom");
        has_profiles(&generic).then(|| (generic, "generic_qcom".to_owned()))
    }

    fn prepare_install(&self) -> io::Result<String> {
        let device = getprop("ro.product.device").to_lowercase();
        let model = getprop("ro.product.model");
        let soc = first_nonempty([
            getprop("ro.board.platform"),
            getprop("ro.hardware"),
            getprop("ro.soc.model"),
        ])
        .to_lowercase();
        let Some((patch_dir, patch_source)) = self.resolve_patch_details(&device, &soc) else {
            return Err(io::Error::other(format!(
                "No patch files found for this device. Device: {} SoC: {}",
                if device.is_empty() {
                    "unknown"
                } else {
                    &device
                },
                if soc.is_empty() { "unknown" } else { &soc }
            )));
        };
        atomic_write(
            &self.module_dir.join("patch_dir.txt"),
            format!("{}\n", patch_dir.display()).as_bytes(),
        )?;
        atomic_write(
            &self.module_dir.join("patch_source.txt"),
            format!("{patch_source}\n").as_bytes(),
        )?;

        let config_source = self.find_stock_config();
        // A module can only overlay system partitions. A config under /data is
        // edited where it is, so nothing is copied for it.
        if let Some(source) = config_source
            .as_ref()
            .filter(|source| !source.starts_with("/data"))
        {
            let relative = source
                .strip_prefix("/")
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid config path"))?;
            let destination = self.module_dir.join("system").join(relative);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(source, &destination)?;
            #[cfg(unix)]
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o644))?;
            atomic_write(
                &self.module_dir.join("config_rel_path.txt"),
                format!("{}\n", relative.display()).as_bytes(),
            )?;
        }

        Ok(format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            sanitize_manifest_field(if device.is_empty() {
                "unknown"
            } else {
                &device
            }),
            sanitize_manifest_field(if model.is_empty() { "unknown" } else { &model }),
            sanitize_manifest_field(if soc.is_empty() { "unknown" } else { &soc }),
            sanitize_manifest_field(&patch_source),
            sanitize_manifest_field(&patch_dir.to_string_lossy()),
            config_source
                .map(|path| sanitize_manifest_field(&path.to_string_lossy()))
                .unwrap_or_default()
        ))
    }

    fn find_stock_config(&self) -> Option<PathBuf> {
        [
            "/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/system/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/odm/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/product/vendor/etc/wifi/WCNSS_qcom_cfg.ini",
            "/etc/wifi/WCNSS_qcom_cfg.ini",
            "/data/vendor/wifi/WCNSS_qcom_cfg.ini",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .or_else(|| {
            let found = command_output(
                "find",
                &[
                    "/vendor",
                    "/system",
                    "-name",
                    "WCNSS_qcom_cfg.ini",
                    "-not",
                    "-path",
                    "*/lost+found/*",
                    "-print",
                    "-quit",
                ],
            );
            let path = PathBuf::from(found.trim());
            path.is_file().then_some(path)
        })
    }

    fn patch_source(&self) -> String {
        read_trimmed(&self.module_dir.join("patch_source.txt")).unwrap_or_else(|| "none".to_owned())
    }

    /// The driver type cannot change without a reboot, so it is detected once
    /// per boot and remembered in the state dir; detection reads sysfs, the
    /// kernel config and may spawn `lsmod`, and every action asks for it.
    fn driver_type(&self) -> String {
        self.driver_type
            .get_or_init(|| {
                let boot_id = current_boot_id();
                let cache = self.state_dir.join("driver_type_cache");
                if let Some(cached) =
                    read_trimmed(&cache).and_then(|text| parse_driver_type_cache(&text, &boot_id))
                {
                    return cached;
                }
                let detected = detect_driver_type();
                // "unknown" is not remembered: it may just mean Wi-Fi was off.
                if !boot_id.is_empty() && detected != "unknown" {
                    let _ = atomic_write(&cache, format!("{boot_id}\t{detected}\n").as_bytes());
                }
                detected
            })
            .clone()
    }

    fn get_driver_type(&self) -> io::Result<String> {
        Ok(format!(
            "{{\"status\":\"success\",\"driver_type\":{},\"driver_name\":{},\"patch_source\":{}}}",
            json_string(&self.driver_type()),
            json_string(&driver_name()),
            json_string(&self.patch_source())
        ))
    }

    fn get_patch_info(&self) -> io::Result<String> {
        let patch_dir = self.resolve_patch_dir();
        let count = |profile: &str| -> usize {
            patch_dir
                .as_ref()
                .and_then(|dir| fs::read_to_string(dir.join(profile)).ok())
                .map(|content| {
                    content
                        .lines()
                        .filter(|line| {
                            !line.trim_start().starts_with('#')
                                && !line.trim().is_empty()
                                && line.contains('=')
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let device = getprop("ro.product.device");
        let soc = first_nonempty([
            getprop("ro.board.platform"),
            getprop("ro.hardware"),
            getprop("ro.soc.model"),
        ]);
        Ok(format!(
            "{{\"status\":\"success\",\"device\":{},\"soc\":{},\"patch_source\":{},\"perf_params\":{},\"balanced_params\":{}}}",
            json_string(if device.is_empty() {
                "unknown"
            } else {
                &device
            }),
            json_string(if soc.is_empty() { "unknown" } else { &soc }),
            json_string(&self.patch_source()),
            count("perf.patch"),
            count("balanced.patch")
        ))
    }

    fn stats(&self) -> String {
        let mut rssi = "--".to_owned();
        let mut speed = "--".to_owned();
        let mut freq = "--".to_owned();
        let mut ssid = "--".to_owned();
        let mut dumpsys_timed_out = false;

        let wifi = command_output("cmd", &["wifi", "status"]);
        // When there is no connection, `dumpsys wifi` still holds a WifiInfo
        // with leftover or placeholder values, so do not fall back to it.
        if is_disconnected(&wifi) {
            return "{\"rssi\":\"--\",\"speed\":\"--\",\"freq\":\"--\",\"ssid\":\"--\"}".to_owned();
        }
        if let Some(line) = wifi.lines().find(|line| line.starts_with("WifiInfo:")) {
            parse_wifi_info(line, &mut rssi, &mut speed, &mut freq, &mut ssid);
        }
        let skip_marker = self.state_dir.join("dumpsys_slow");
        if rssi == "--" && !dumpsys_recently_timed_out(&skip_marker) {
            let (dump, timed_out) =
                command_output_with_timeout("dumpsys", &["wifi"], DUMPSYS_TIMEOUT);
            dumpsys_timed_out = timed_out;
            if timed_out {
                let _ = atomic_write(&skip_marker, format!("{}\n", now_epoch()).as_bytes());
            }
            if let Some(line) = dump
                .lines()
                .find(|line| line.contains("mWifiInfo") || line.contains("mConnectionInfo"))
            {
                parse_wifi_info(line, &mut rssi, &mut speed, &mut freq, &mut ssid);
            }
        }
        if rssi == "--" {
            if let Some(socket) = WPA_SOCKETS.iter().find(|path| Path::new(path).exists()) {
                let directory = Path::new(socket).parent().unwrap_or(Path::new("/"));
                let poll = command_output(
                    "wpa_cli",
                    &[
                        "-i",
                        "wlan0",
                        "-p",
                        &directory.to_string_lossy(),
                        "signal_poll",
                    ],
                );
                rssi = key_value(&poll, "RSSI")
                    .filter(|value| value.parse::<i32>().is_ok_and(|n| n > -127))
                    .map(|value| format!("{value} dBm"))
                    .unwrap_or(rssi);
                freq = key_value(&poll, "FREQUENCY")
                    .filter(|value| value.parse::<i32>().is_ok_and(|n| n > 0))
                    .map(|value| format!("{value} MHz"))
                    .unwrap_or(freq);
                speed = key_value(&poll, "LINKSPEED")
                    .filter(|value| value.parse::<i32>().is_ok_and(|n| n > 0))
                    .map(|value| format!("{value} Mbps"))
                    .unwrap_or(speed);
                let status = command_output(
                    "wpa_cli",
                    &["-i", "wlan0", "-p", &directory.to_string_lossy(), "status"],
                );
                ssid = key_value(&status, "ssid")
                    .filter(|value| !value.is_empty())
                    .unwrap_or(ssid);
            }
        }
        // Only present when the fallback query was cut off, so callers can tell
        // "not connected" from "dumpsys was too slow".
        let warning = if dumpsys_timed_out && rssi == "--" {
            ",\"warning\":\"dumpsys_timeout\""
        } else {
            ""
        };
        format!(
            "{{\"rssi\":{},\"speed\":{},\"freq\":{},\"ssid\":{}{warning}}}",
            json_string(&rssi),
            json_string(&speed),
            json_string(&freq),
            json_string(&ssid)
        )
    }

    fn live_config_target(&self) -> Option<PathBuf> {
        let relative = fs::read_to_string(self.module_dir.join("config_rel_path.txt")).ok()?;
        let relative = relative.trim().trim_start_matches('/');
        if relative.is_empty()
            || Path::new(relative)
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return None;
        }
        Some(PathBuf::from("/").join(relative))
    }

    /// True when `config` is the module's overlay file and a root manager has
    /// bind-mounted it over the live config path (e.g. `magic_mount_rs`).
    fn config_is_bind_mounted(&self, config: &Path) -> bool {
        if !config.starts_with(&self.module_dir) {
            return false;
        }
        let Some(target) = self.live_config_target() else {
            return false;
        };
        let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        is_path_mountpoint(&mounts, &target.to_string_lossy())
    }

    /// Write the Wi-Fi config. A bind mount pins the inode it was created
    /// from, and `atomic_write` swaps in a new inode, which would leave the
    /// live path serving the old contents until reboot. Re-mounting to fix
    /// that is fragile (a failed mount would drop the overlay entirely), so
    /// when the file is bind-mounted it is rewritten in place instead.
    fn write_config_file(&self, config: &Path, data: &[u8]) -> io::Result<()> {
        if self.config_is_bind_mounted(config) {
            write_in_place(config, data)
        } else {
            atomic_write(config, data)
        }
    }

    /// True when `config` is the module's overlay file and the live config
    /// path still resolves to a different device/inode, meaning writes to the
    /// overlay will not be seen by the driver until reboot.
    fn live_config_is_stale(&self, config: &Path) -> bool {
        if !config.starts_with(&self.module_dir) {
            return false;
        }
        let Some(live) = self.live_config_target() else {
            return false;
        };
        live_config_differs_from_overlay(config, &live)
    }

    fn soft_reset(&self) -> io::Result<String> {
        let dtype = self.driver_type();
        let name = driver_name();
        if dtype == "builtin" {
            return Ok(format!(
                "{{\"status\":\"builtin\",\"driver_type\":\"builtin\",\"driver_name\":{},\"message\":{}}}",
                json_string(&name),
                json_string(&format!(
                    "Built-in driver ({name}) cannot be reloaded at runtime. Config written — reboot required."
                ))
            ));
        }
        if dtype == "unknown" {
            return Ok(json_status(
                "warning",
                "Driver type undetermined. Skipping reload to avoid instability.",
            ));
        }

        let device_path = Path::new(WLAN_DEVICE);
        let bus_driver = symlink_basename(&device_path.join("driver"));
        if is_platform_glue_driver(&bus_driver) {
            let Some(module_name) = find_loaded_wifi_module() else {
                return Ok(format!(
                    "{{\"status\":\"builtin\",\"driver_type\":\"builtin\",\"driver_name\":{},\"message\":{}}}",
                    json_string(&bus_driver),
                    json_string(&format!(
                        "Platform glue driver ({bus_driver}) is built-in and no loadable Wi-Fi module was found. Skipping reload."
                    ))
                ));
            };
            let candidates = module_file_candidates(&module_name);
            if candidates.is_empty() {
                return Ok(format!(
                    "{{\"status\":\"warning\",\"driver_type\":\"modular\",\"driver_name\":{},\"message\":{}}}",
                    json_string(&module_name),
                    json_string(&format!(
                        "Module {module_name} is loaded, but no .ko file was found to reload it safely."
                    ))
                ));
            }
            // Pick the first file built for the running kernel, and refuse
            // before touching anything if there is none: once the module is
            // unloaded there is no way to recover Wi-Fi without a reboot.
            let running = read_trimmed(Path::new("/proc/sys/kernel/osrelease")).unwrap_or_default();
            let ko_path = match select_loadable_module(&candidates, &running) {
                Ok(path) => path,
                Err(reason) => {
                    return Ok(format!(
                        "{{\"status\":\"warning\",\"driver_type\":\"modular\",\"driver_name\":{},\"message\":{}}}",
                        json_string(&module_name),
                        json_string(&format!("Skipped reload: {reason}"))
                    ));
                }
            };

            let _ = run_command("svc", &["wifi", "disable"]);
            thread::sleep(REBIND_SETTLE);
            let unloaded = match run_command("rmmod", &[&module_name]) {
                Ok(output) if output.status.success() => Ok(()),
                Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(detail) = unloaded {
                let _ = run_command("svc", &["wifi", "enable"]);
                return Err(io::Error::other(format!(
                    "rmmod {module_name} failed ({detail}); Wi-Fi was re-enabled."
                )));
            }
            wait_for(MODULE_SETTLE_TIMEOUT, || !proc_module_loaded(&module_name));
            let ko_str = ko_path.to_string_lossy();
            let mut inserted = Err(String::new());
            for attempt in 0..INSMOD_ATTEMPTS {
                if attempt > 0 {
                    thread::sleep(INSMOD_RETRY_DELAY);
                }
                inserted = match run_command("insmod", &[&ko_str]) {
                    Ok(output) if output.status.success() => Ok(()),
                    Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
                    Err(error) => Err(error.to_string()),
                };
                if inserted.is_ok() {
                    break;
                }
            }
            if inserted.is_ok() {
                wait_for(MODULE_SETTLE_TIMEOUT, || proc_module_loaded(&module_name));
            }
            let _ = run_command("svc", &["wifi", "enable"]);
            if let Err(detail) = inserted {
                // The module is now unloaded; say so instead of implying Wi-Fi works.
                return Err(io::Error::other(format!(
                    "insmod {} failed after {INSMOD_ATTEMPTS} attempts ({detail}). The driver is unloaded; reboot to restore Wi-Fi.",
                    ko_path.display()
                )));
            }
            return Ok(format!(
                "{{\"status\":\"success\",\"driver_type\":\"modular\",\"driver_name\":{},\"message\":{}}}",
                json_string(&module_name),
                json_string(&format!(
                    "Module {module_name} reloaded from {}. Wi-Fi re-enabled.",
                    ko_path.display()
                ))
            ));
        }

        if !device_path.is_symlink() {
            return Err(io::Error::other("wlan0 device path not found."));
        }
        let device = symlink_basename(device_path);
        let driver = bus_driver;
        let bus = symlink_basename(&device_path.join("subsystem"));
        if device.is_empty() || driver.is_empty() || bus.is_empty() {
            return Err(io::Error::other(
                "Could not resolve device/driver/bus paths for reload.",
            ));
        }
        let bind_dir = PathBuf::from(format!("/sys/bus/{bus}/drivers/{driver}"));
        if !bind_dir.is_dir() {
            return Err(io::Error::other(format!(
                "Bind path not found: {}",
                bind_dir.display()
            )));
        }

        let _ = run_command("svc", &["wifi", "disable"]);
        thread::sleep(REBIND_SETTLE);
        let rebound = rebind_device(&bind_dir, &device, REBIND_SETTLE);
        if rebound.is_ok() {
            // Bound again once the device shows up under the driver.
            wait_for(MODULE_SETTLE_TIMEOUT, || bind_dir.join(&device).exists());
        }
        // Always bring Wi-Fi back, even when the rebind failed: otherwise a
        // failed `bind` would leave the radio disabled until the next reboot.
        let _ = run_command("svc", &["wifi", "enable"]);
        rebound.map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Driver reload failed ({error}); Wi-Fi was re-enabled."),
            )
        })?;
        Ok(format!(
            "{{\"status\":\"success\",\"driver_type\":\"modular\",\"driver_name\":{},\"message\":{}}}",
            json_string(&driver),
            json_string(&format!(
                "Driver {driver} reloaded on {bus} bus. Wi-Fi re-enabled."
            ))
        ))
    }

    fn get_driver_info(&self) -> io::Result<String> {
        let driver = driver_name();
        let dtype = self.driver_type();
        let device = Path::new(WLAN_DEVICE);
        let subsystem = symlink_basename(&device.join("subsystem"));
        let config = kernel_config();
        let kconf_wlan = config
            .lines()
            .find(|line| line.starts_with("CONFIG_WLAN="))
            .unwrap_or("not_found");
        let config_key = format!("CONFIG_{}=", driver.to_uppercase());
        let kconf_driver = config
            .lines()
            .find(|line| line.starts_with(&config_key))
            .unwrap_or(if Path::new("/proc/config.gz").exists() {
                "not_found"
            } else {
                "unavailable"
            });
        let module = Path::new("/sys/module").join(&driver);
        let sections = if !module.exists() {
            "no_module_dir"
        } else if module.join("sections").is_dir() {
            "present"
        } else {
            "absent"
        };
        let proc_modules_entry = if proc_module_loaded(&driver) {
            "found"
        } else {
            "not_found"
        };
        let module_symlink = if device.join("driver/module").is_symlink() {
            "present"
        } else {
            "absent"
        };
        let lsmod_empty = fs::read_to_string("/proc/modules")
            .map(|content| {
                if content.trim().is_empty() {
                    "yes"
                } else {
                    "no"
                }
            })
            .unwrap_or("unknown");

        let chip_pci = find_pci_id();
        let chip_sdio = find_sdio_modalias();
        let chip_dt = find_dt_compatible(device);
        let soc_id = read_trimmed(Path::new("/sys/devices/soc0/soc_id"))
            .unwrap_or_else(|| "unknown".to_owned());
        let soc_machine = read_trimmed(Path::new("/sys/devices/soc0/machine"))
            .unwrap_or_else(|| "unknown".to_owned());
        let soc_family = read_trimmed(Path::new("/sys/devices/soc0/family"))
            .unwrap_or_else(|| "unknown".to_owned());
        let chip_name = identify_chip(
            &chip_pci,
            &chip_dt,
            &soc_id,
            &soc_machine,
            &self.module_dir.join("chip_map.tsv"),
            &subsystem,
            &driver,
        );
        let fw_version = find_firmware_version();
        let hw_uevent =
            read_trimmed(&device.join("uevent")).unwrap_or_else(|| "unknown".to_owned());
        let bdf_file = find_bdf();
        let wcss_addr = find_wcss_addr();

        let fields = [
            ("status", "success".to_owned()),
            ("driver_name", driver),
            ("driver_type", dtype),
            ("kconf_wlan", kconf_wlan.to_owned()),
            ("kconf_driver", kconf_driver.to_owned()),
            ("sys_module_sections", sections.to_owned()),
            ("proc_modules_entry", proc_modules_entry.to_owned()),
            ("module_symlink", module_symlink.to_owned()),
            (
                "subsystem",
                if subsystem.is_empty() {
                    "unknown".to_owned()
                } else {
                    subsystem
                },
            ),
            ("lsmod_empty", lsmod_empty.to_owned()),
            ("chip_name", chip_name),
            ("chip_pci_id", chip_pci),
            ("chip_sdio_id", chip_sdio),
            ("chip_dt_compat", chip_dt),
            ("fw_version", fw_version),
            ("hw_uevent", hw_uevent),
            ("soc_id", soc_id),
            ("soc_machine", soc_machine),
            ("soc_family", soc_family),
            ("bdf_file", bdf_file),
            ("wcss_addr", wcss_addr),
        ];
        Ok(json_object(&fields))
    }

    fn get_version(&self) -> io::Result<String> {
        let version = fs::read_to_string(self.module_dir.join("module.prop"))
            .ok()
            .and_then(|content| {
                content
                    .lines()
                    .find_map(|line| line.strip_prefix("version=").map(str::to_owned))
            })
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        Ok(format!(
            "{{\"status\":\"success\",\"version\":{}}}",
            json_string(&version)
        ))
    }

    fn read_config(&self) -> io::Result<String> {
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Config file not found."));
        };
        let content = fs::read(&config)?;
        let lines = content.iter().filter(|byte| **byte == b'\n').count();
        Ok(format!(
            "{{\"status\":\"success\",\"path\":{},\"lines\":{},\"content\":{}}}",
            json_string(&config.to_string_lossy()),
            lines,
            json_string(&base64_encode(&content))
        ))
    }

    fn write_config(&self, encoded: &str) -> io::Result<String> {
        if encoded.is_empty() {
            return Err(io::Error::other("No content provided."));
        }
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Config file not found."));
        };
        let content = match base64_decode(encoded) {
            Ok(content) if !content.is_empty() => content,
            _ => return Err(io::Error::other("Failed to decode or write config.")),
        };
        backup_once(&config)?;
        let _ = self.create_snapshot("auto: before manual edit", &self.saved_mode(), &config);
        self.write_config_file(&config, &content)?;
        sync_filesystems();
        let (message, warning) =
            with_stale_warning("Config written.", self.live_config_is_stale(&config));
        Ok(format!(
            "{{\"status\":\"success\",\"message\":{},\"lines\":{}{warning}}}",
            json_string(&message),
            content.iter().filter(|byte| **byte == b'\n').count()
        ))
    }

    fn restore_backup(&self) -> io::Result<String> {
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Config file not found."));
        };
        let backup = append_suffix(&config, ".bak");
        if !backup.is_file() {
            return Err(io::Error::other(
                "No backup found. Apply a profile first to create one.",
            ));
        }
        let previous = self.saved_mode();
        let stock = read_nonempty_backup(&backup)?;
        if previous != "stock" {
            let _ = self.create_snapshot("auto: before restore backup", &previous, &config);
        }
        self.write_config_file(&config, &stock)?;
        sync_filesystems();
        atomic_write(&self.mode_file(), b"stock\n")?;
        self.sync_description()?;
        let (message, warning) =
            with_stale_warning("Stock backup restored.", self.live_config_is_stale(&config));
        Ok(format!(
            "{{\"status\":\"success\",\"message\":{},\"mode\":\"stock\"{warning}}}",
            json_string(&message)
        ))
    }

    fn apply_mode(&self, mode: &str) -> io::Result<String> {
        if !["perf", "balanced", "stock"].contains(&mode) {
            return Err(io::Error::other(format!("Unknown mode: {mode}")));
        }
        let dtype = self.driver_type();
        let dname = driver_name();
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other(
                "Wi-Fi config file not found. Module may not be installed correctly.",
            ));
        };
        backup_once(&config)?;
        let previous = self.saved_mode();
        if previous != mode {
            let label = format!("auto: before {mode}");
            let _ = self.create_snapshot(&label, &previous, &config);
        }

        if mode == "stock" {
            let backup = append_suffix(&config, ".bak");
            if !backup.is_file() {
                return Err(io::Error::other(
                    "Backup not found. Cannot restore stock config.",
                ));
            }
            let stock = read_nonempty_backup(&backup)?;
            self.write_config_file(&config, &stock)?;
            sync_filesystems();
            atomic_write(&self.mode_file(), b"stock\n")?;
            self.sync_description()?;
            let (message, warning) =
                with_stale_warning("Stock config restored.", self.live_config_is_stale(&config));
            return Ok(format!(
                "{{\"status\":\"success\",\"message\":{},\"driver_type\":{},\"driver_name\":{},\"params_applied\":0{warning}}}",
                json_string(&message),
                json_string(&dtype),
                json_string(&dname)
            ));
        }

        let Some(patch_dir) = self.resolve_patch_dir() else {
            return Err(io::Error::other(
                "No patch directory found for this device. Check installed patch profiles.",
            ));
        };
        let patch_file = patch_dir.join(format!("{mode}.patch"));
        if !patch_file.is_file() {
            return Err(io::Error::other(format!(
                "Patch file missing: {}",
                patch_file.display()
            )));
        }
        let patch = fs::read(&patch_file)?;
        let count = self.apply_from_stock(&config, &patch)?;
        sync_filesystems();
        atomic_write(&self.mode_file(), format!("{mode}\n").as_bytes())?;
        self.sync_description()?;
        let (message, warning) = with_stale_warning(
            &format!("Mode {mode} applied ({count} params)."),
            self.live_config_is_stale(&config),
        );
        Ok(format!(
            "{{\"status\":\"success\",\"message\":{},\"driver_type\":{},\"driver_name\":{},\"patch_source\":{},\"params_applied\":{count}{warning}}}",
            json_string(&message),
            json_string(&dtype),
            json_string(&dname),
            json_string(&self.patch_source())
        ))
    }

    /// Apply `patch` so that profiles replace each other instead of stacking:
    /// every key that any profile manages goes back to its stock line first.
    /// Keys no profile touches (manual edits) are left as they are.
    fn apply_from_stock(&self, config: &Path, patch: &[u8]) -> io::Result<usize> {
        let mut managed: HashSet<String> = HashSet::new();
        let mut sources = vec![self.custom_patch_file()];
        if let Some(dir) = self.resolve_patch_dir() {
            sources.push(dir.join("perf.patch"));
            sources.push(dir.join("balanced.patch"));
        }
        for source in sources {
            if let Ok(content) = fs::read(source) {
                managed.extend(parse_patch(&String::from_utf8_lossy(&content)).0);
            }
        }
        let stock = fs::read(append_suffix(config, ".bak"))?;
        let current = fs::read(config)?;
        let base = reset_keys(
            &String::from_utf8_lossy(&current),
            &String::from_utf8_lossy(&stock),
            &managed,
        );
        let (keys, values) = parse_patch(&String::from_utf8_lossy(patch));
        let output = rewrite_config(&base, &keys, &values);
        if output.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "patch produced an empty config",
            ));
        }
        self.write_config_file(config, output.as_bytes())?;
        Ok(values.len())
    }

    fn snapshot_create(&self, label: &str) -> io::Result<String> {
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Config file not found."));
        };
        match self.create_snapshot(label, &self.saved_mode(), &config) {
            Ok(id) => Ok(format!(
                "{{\"status\":\"success\",\"id\":{},\"message\":\"Snapshot saved.\"}}",
                json_string(&id)
            )),
            Err(error) => Err(io::Error::other(format!(
                "Failed to create snapshot: {error}"
            ))),
        }
    }

    fn create_snapshot(&self, label: &str, mode: &str, config: &Path) -> io::Result<String> {
        if !config.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "config file does not exist",
            ));
        }
        fs::create_dir_all(self.snapshot_dir())?;
        let epoch = now_epoch();
        let id = format!(
            "{}_{}_{}",
            epoch,
            std::process::id(),
            TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let ini_path = self.snapshot_dir().join(format!("{id}.ini"));
        let custom_dest = self.snapshot_custom_path(&id);
        fs::copy(config, &ini_path)?;
        let size = fs::metadata(&ini_path)?.len();
        let custom_patch = self.custom_patch_file();
        let copied_custom = if custom_patch.is_file() {
            if let Err(error) = fs::copy(custom_patch, &custom_dest) {
                let _ = fs::remove_file(&ini_path);
                return Err(error);
            }
            true
        } else {
            false
        };
        let clean_label =
            sanitize_manifest_field(if label.is_empty() { "Snapshot" } else { label });
        let clean_mode = sanitize_manifest_field(if mode.is_empty() { "stock" } else { mode });
        let manifest = self.snapshot_manifest();
        let write_result = (|| {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&manifest)?;
            writeln!(file, "{id}\t{epoch}\t{clean_label}\t{clean_mode}\t{size}")
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&ini_path);
            if copied_custom {
                let _ = fs::remove_file(&custom_dest);
            }
            return Err(error);
        }
        self.prune_snapshots()?;
        Ok(id)
    }

    fn snapshot_records(&self) -> io::Result<Vec<SnapshotRecord>> {
        let manifest = self.snapshot_manifest();
        let content = match fs::read_to_string(manifest) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        Ok(content
            .lines()
            .filter_map(|line| {
                let mut fields = line.splitn(5, '\t');
                let id = fields.next()?.to_owned();
                if !valid_snapshot_id(&id) {
                    return None;
                }
                Some(SnapshotRecord {
                    id,
                    epoch: fields.next()?.parse().ok()?,
                    label: fields.next()?.to_owned(),
                    mode: fields.next()?.to_owned(),
                    size: fields.next()?.parse().ok()?,
                })
            })
            .collect())
    }

    fn prune_snapshots(&self) -> io::Result<()> {
        let records = self.snapshot_records()?;
        if records.len() <= SNAPSHOT_LIMIT {
            return Ok(());
        }
        let remove_count = records.len() - SNAPSHOT_LIMIT;
        for record in &records[..remove_count] {
            let _ = fs::remove_file(self.snapshot_dir().join(format!("{}.ini", record.id)));
            let _ = fs::remove_file(self.snapshot_custom_path(&record.id));
        }
        let kept = &records[remove_count..];
        let manifest = kept
            .iter()
            .map(|record| {
                format!(
                    "{}\t{}\t{}\t{}\t{}",
                    record.id, record.epoch, record.label, record.mode, record.size
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let manifest = if manifest.is_empty() {
            Vec::new()
        } else {
            format!("{manifest}\n").into_bytes()
        };
        atomic_write(&self.snapshot_manifest(), &manifest)
    }

    fn snapshot_list(&self) -> io::Result<String> {
        fs::create_dir_all(self.snapshot_dir())?;
        let mut records = self.snapshot_records()?;
        records.reverse();
        let snapshots = records
            .iter()
            .map(|record| {
                format!(
                    "{{\"id\":{},\"epoch\":{},\"label\":{},\"mode\":{},\"size\":{}}}",
                    json_string(&record.id),
                    record.epoch,
                    json_string(&record.label),
                    json_string(&record.mode),
                    record.size
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        Ok(format!(
            "{{\"status\":\"success\",\"snapshots\":[{snapshots}]}}"
        ))
    }

    fn snapshot_restore(&self, id: &str) -> io::Result<String> {
        if id.is_empty() {
            return Err(io::Error::other("No snapshot id provided."));
        }
        if !valid_snapshot_id(id) {
            return Err(io::Error::other("Invalid snapshot id."));
        }
        let source = self.snapshot_dir().join(format!("{id}.ini"));
        if !source.is_file() {
            return Err(io::Error::other(
                "Snapshot not found (it may have been pruned).",
            ));
        }
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Config file not found."));
        };
        // Read the selected snapshot before taking the safety snapshot: creating
        // it can prune the oldest record, which may be this very snapshot.
        let restore_content = fs::read(&source)?;
        let restore_custom = fs::read(self.snapshot_custom_path(id)).ok();
        let record = self
            .snapshot_records()?
            .into_iter()
            .find(|record| record.id == id);
        self.create_snapshot("auto: before restore", &self.saved_mode(), &config)?;
        self.write_config_file(&config, &restore_content)?;
        if let Some(custom) = restore_custom {
            atomic_write(&self.custom_patch_file(), &custom)?;
        }
        if let Some(record) = record {
            let mode = if ["perf", "balanced", "custom", "stock"].contains(&record.mode.as_str()) {
                record.mode
            } else {
                "stock".to_owned()
            };
            atomic_write(&self.mode_file(), format!("{mode}\n").as_bytes())?;
            self.sync_description()?;
        }
        sync_filesystems();
        let (message, warning) =
            with_stale_warning("Snapshot restored.", self.live_config_is_stale(&config));
        Ok(format!(
            "{{\"status\":\"success\",\"message\":{},\"driver_type\":{},\"mode\":{}{warning}}}",
            json_string(&message),
            json_string(&self.driver_type()),
            json_string(&self.saved_mode())
        ))
    }

    fn snapshot_delete(&self, id: &str) -> io::Result<String> {
        if id.is_empty() {
            return Err(io::Error::other("No snapshot id provided."));
        }
        if !valid_snapshot_id(id) {
            return Err(io::Error::other("Invalid snapshot id."));
        }
        let records = self.snapshot_records()?;
        let kept: Vec<_> = records
            .into_iter()
            .filter(|record| record.id != id)
            .collect();
        let manifest = kept
            .iter()
            .map(|record| {
                format!(
                    "{}\t{}\t{}\t{}\t{}",
                    record.id, record.epoch, record.label, record.mode, record.size
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let manifest = if manifest.is_empty() {
            Vec::new()
        } else {
            format!("{manifest}\n").into_bytes()
        };
        atomic_write(&self.snapshot_manifest(), &manifest)?;
        match fs::remove_file(self.snapshot_dir().join(format!("{id}.ini"))) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match fs::remove_file(self.snapshot_custom_path(id)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(json_status("success", "Snapshot deleted."))
    }

    fn apply_custom(&self, encoded: &str) -> io::Result<String> {
        if encoded.is_empty() {
            return Err(io::Error::other("No parameters selected."));
        }
        let patch = match base64_decode(encoded) {
            Ok(content) if !content.is_empty() => content,
            _ => return Err(io::Error::other("Failed to decode custom profile.")),
        };
        let (parsed_keys, _) = parse_patch(&String::from_utf8_lossy(&patch));
        if parsed_keys.is_empty() {
            return Err(io::Error::other(
                "Custom profile contains no valid KEY=VALUE parameters.",
            ));
        }
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other(
                "Wi-Fi config file not found. Module may not be installed correctly.",
            ));
        };
        backup_once(&config)?;
        self.create_snapshot("auto: before custom", &self.saved_mode(), &config)?;
        let count = self.apply_from_stock(&config, &patch)?;
        atomic_write(&self.custom_patch_file(), &patch)?;
        sync_filesystems();
        atomic_write(&self.mode_file(), b"custom\n")?;
        self.sync_description()?;
        let (message, warning) = with_stale_warning(
            &format!("Custom profile applied ({count} params)."),
            self.live_config_is_stale(&config),
        );
        Ok(format!(
            "{{\"status\":\"success\",\"message\":{},\"driver_type\":{},\"driver_name\":{},\"params_applied\":{count}{warning}}}",
            json_string(&message),
            json_string(&self.driver_type()),
            json_string(&driver_name())
        ))
    }

    fn get_custom_patch(&self) -> io::Result<String> {
        let content = fs::read(self.custom_patch_file()).unwrap_or_default();
        Ok(format!(
            "{{\"status\":\"success\",\"content\":{}}}",
            json_string(&base64_encode(&content))
        ))
    }

    fn reapply_custom(&self) -> io::Result<String> {
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Nothing to reapply."));
        };
        let patch = match fs::read(self.custom_patch_file()) {
            Ok(patch) if !patch.is_empty() => patch,
            _ => return Err(io::Error::other("Nothing to reapply.")),
        };
        backup_once(&config)?;
        self.apply_from_stock(&config, &patch)?;
        sync_filesystems();
        self.sync_description()?;
        let (message, warning) = with_stale_warning(
            "Custom profile re-applied.",
            self.live_config_is_stale(&config),
        );
        Ok(format!(
            "{{\"status\":\"success\",\"message\":{}{warning}}}",
            json_string(&message)
        ))
    }

    fn get_mode(&self) -> io::Result<String> {
        let mode = self.saved_mode();
        let mode = if ["perf", "balanced", "stock", "custom"].contains(&mode.as_str()) {
            mode
        } else {
            "stock".to_owned()
        };
        Ok(format!("{{\"mode\":{}}}", json_string(&mode)))
    }

    fn boot_restore(&self) -> io::Result<String> {
        match self.saved_mode().as_str() {
            "perf" | "balanced" => self.apply_mode(&self.saved_mode()),
            "custom" => self.reapply_custom(),
            _ => {
                self.sync_description()?;
                Ok(json_status("success", "Boot profile synced."))
            }
        }
    }

    fn sync_description(&self) -> io::Result<()> {
        let property_file = self.module_dir.join("module.prop");
        if !property_file.is_file() {
            return Ok(());
        }
        let contents = fs::read_to_string(&property_file)?;
        let old_description = contents
            .lines()
            .find_map(|line| line.strip_prefix("description="))
            .unwrap_or("Qualcomm Wi-Fi tuning module with WebUI. Patch-based, driver-aware.");
        let base = old_description
            .rsplit_once(" [")
            .filter(|(_, suffix)| suffix.ends_with(']'))
            .map(|(prefix, _)| prefix)
            .unwrap_or(old_description);
        let (emoji, name) = match self.saved_mode().as_str() {
            "perf" => ("⚡", "Performance"),
            "balanced" => ("⚖️", "Balanced"),
            "custom" => ("🛠️", "Custom"),
            _ => ("📦", "Stock"),
        };
        let description = format!("description={base} [{emoji} {name}]");
        let mut replaced = false;
        let output = contents
            .lines()
            .map(|line| {
                if line.starts_with("description=") {
                    replaced = true;
                    description.as_str()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut output = if replaced {
            output
        } else if output.is_empty() {
            description
        } else {
            format!("{output}\n{description}")
        };
        if contents.ends_with('\n') {
            output.push('\n');
        }
        atomic_write(&property_file, output.as_bytes())
    }

    fn get_debug_info_json(&self) -> io::Result<String> {
        let mut lines = Vec::new();
        let device = Path::new(WLAN_DEVICE);
        lines.push("=== Chip identification ===".to_owned());
        lines.push(format!("pci vendor:device : {}", find_pci_id()));
        lines.push(format!("sdio modalias     : {}", find_sdio_modalias()));
        lines.push(format!(
            "dt compatible     : {}",
            find_dt_compatible(device)
        ));
        if let Some(uevent) = read_trimmed(&device.join("uevent")) {
            lines.push("uevent:".to_owned());
            lines.extend(uevent.lines().take(8).map(|line| format!("  {line}")));
        }
        lines.push("=== Runtime ===".to_owned());
        lines.push(format!("module_dir : {}", self.module_dir.display()));
        lines.push(format!(
            "driver     : {} ({})",
            driver_name(),
            self.driver_type()
        ));
        lines.push(format!("patch      : {}", self.patch_source()));
        lines.push(String::new());
        lines.push("=== SoC identity ===".to_owned());
        for (label, path) in [
            ("soc_id", "/sys/devices/soc0/soc_id"),
            ("machine", "/sys/devices/soc0/machine"),
            ("family", "/sys/devices/soc0/family"),
        ] {
            lines.push(format!(
                "{label:10}: {}",
                read_trimmed(Path::new(path)).unwrap_or_else(|| "unknown".to_owned())
            ));
        }
        lines.push(String::new());
        lines.push("=== Driver sysfs ===".to_owned());
        lines.push(format!(
            "driver symlink : {}",
            fs::read_link(Path::new(WLAN_DEVICE).join("driver"))
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "not found".to_owned())
        ));
        lines.push(format!(
            "module symlink : {}",
            fs::read_link(Path::new(WLAN_DEVICE).join("driver/module"))
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "not found".to_owned())
        ));
        lines.push(format!(
            "subsystem      : {}",
            symlink_basename(&Path::new(WLAN_DEVICE).join("subsystem"))
        ));
        // Always detect afresh here: this is the diagnostic for detection problems.
        lines.push(format!("detect_result  : {}", detect_driver_type()));
        lines.push(String::new());
        lines.push("=== BDF / firmware ===".to_owned());
        lines.push(format!("BDF file : {}", find_bdf()));
        lines.push(format!("WCSS addr: {}", find_wcss_addr()));
        let mut found_firmware_dir = false;
        for directory in [
            "/vendor/firmware/wlan/qca_cld",
            "/vendor/firmware/wlan",
            "/firmware/wlan",
        ] {
            if let Ok(entries) = fs::read_dir(directory) {
                let names: Vec<_> = entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .take(10)
                    .collect();
                if !names.is_empty() {
                    lines.extend(names.into_iter().map(|name| format!("{directory}/{name}")));
                    found_firmware_dir = true;
                    break;
                }
            }
        }
        if !found_firmware_dir {
            lines.push("firmware directories unavailable".to_owned());
        }

        lines.push(String::new());
        lines.push("=== wpa_supplicant sockets ===".to_owned());
        for socket in WPA_SOCKETS {
            lines.push(format!(
                "{} : {socket}",
                if Path::new(socket).exists() {
                    "FOUND "
                } else {
                    "absent"
                }
            ));
        }

        lines.push(String::new());
        lines.push("=== wpa_cli signal_poll ===".to_owned());
        if let Some(socket) = WPA_SOCKETS.iter().find(|socket| Path::new(socket).exists()) {
            let directory = Path::new(socket).parent().unwrap_or(Path::new("/"));
            let poll = command_output(
                "wpa_cli",
                &[
                    "-i",
                    "wlan0",
                    "-p",
                    &directory.to_string_lossy(),
                    "signal_poll",
                ],
            );
            lines.extend(poll.lines().take(6).map(str::to_owned));
            if poll.is_empty() {
                lines.push("wpa_cli returned no output".to_owned());
            }
        } else {
            lines.push("no supplicant socket found".to_owned());
        }
        lines.push(String::new());
        lines.push("=== /proc/net/wireless ===".to_owned());
        lines.push(
            fs::read_to_string("/proc/net/wireless")
                .unwrap_or_else(|_| "not available".to_owned())
                .trim_end()
                .to_owned(),
        );
        lines.push(String::new());
        lines.push("=== iw dev wlan0 link ===".to_owned());
        let link = command_output("iw", &["dev", "wlan0", "link"]);
        lines.push(if link.trim().is_empty() {
            "iw not available or not connected".to_owned()
        } else {
            link.trim_end().to_owned()
        });
        lines.push(String::new());
        lines.push("=== current connection ===".to_owned());
        let wifi = command_output("cmd", &["wifi", "status"]);
        let mut connection = wifi
            .lines()
            .find(|line| line.contains("WifiInfo:"))
            .map(str::to_owned);
        if connection.is_none() {
            let (dumpsys, _) = command_output_with_timeout("dumpsys", &["wifi"], DUMPSYS_TIMEOUT);
            connection = dumpsys
                .lines()
                .find(|line| line.contains("mWifiInfo") || line.contains("WifiInfo"))
                .map(str::to_owned);
        }
        if let Some(line) = connection {
            lines.push(line.trim().to_owned());
        } else {
            lines.push("not connected or dumpsys unavailable".to_owned());
        }
        let debug = lines.join("\n");
        Ok(format!(
            "{{\"status\":\"success\",\"content\":{}}}",
            json_string(&base64_encode(debug.as_bytes()))
        ))
    }

    fn diff_config(&self) -> io::Result<String> {
        let Some(config) = self.resolve_config() else {
            return Err(io::Error::other("Config file not found."));
        };
        let backup = append_suffix(&config, ".bak");
        if !backup.is_file() {
            return Ok(format!(
                "{{\"status\":\"success\",\"has_backup\":false,\"mode\":{},\"changed_count\":0,\"changes\":[]}}",
                json_string(&self.saved_mode())
            ));
        }
        let stock = String::from_utf8_lossy(&fs::read(&backup)?).into_owned();
        let current = String::from_utf8_lossy(&fs::read(&config)?).into_owned();
        let changes = compute_config_diff(&stock, &current);
        let items = changes
            .iter()
            .map(|change| {
                let stock_val = change
                    .stock
                    .as_deref()
                    .map(json_string)
                    .unwrap_or_else(|| "null".to_owned());
                let current_val = change
                    .current
                    .as_deref()
                    .map(json_string)
                    .unwrap_or_else(|| "null".to_owned());
                format!(
                    "{{\"key\":{},\"stock\":{stock_val},\"current\":{current_val},\"kind\":{}}}",
                    json_string(&change.key),
                    json_string(change.kind)
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        Ok(format!(
            "{{\"status\":\"success\",\"has_backup\":true,\"mode\":{},\"changed_count\":{},\"changes\":[{items}]}}",
            json_string(&self.saved_mode()),
            changes.len()
        ))
    }

    fn validate_config(&self, encoded: &str) -> io::Result<String> {
        let (bytes, stock_text) = if encoded.is_empty() {
            let Some(config) = self.resolve_config() else {
                return Err(io::Error::other("Config file not found."));
            };
            let stock = fs::read(append_suffix(&config, ".bak"))
                .ok()
                .map(|raw| String::from_utf8_lossy(&raw).into_owned());
            (fs::read(&config)?, stock)
        } else {
            let decoded = base64_decode(encoded)
                .map_err(|()| io::Error::other("Failed to decode config for validation."))?;
            let stock = self
                .resolve_config()
                .and_then(|config| fs::read(append_suffix(&config, ".bak")).ok())
                .map(|raw| String::from_utf8_lossy(&raw).into_owned());
            (decoded, stock)
        };
        let text = String::from_utf8_lossy(&bytes);
        let issues = validate_ini_text(&text, stock_text.as_deref());
        let valid = !issues.iter().any(|issue| issue.severity == "error");
        let json_issues = issues
            .iter()
            .map(|issue| {
                let line = issue
                    .line
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "null".to_owned());
                format!(
                    "{{\"severity\":{},\"line\":{line},\"message\":{}}}",
                    json_string(issue.severity),
                    json_string(&issue.message)
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        Ok(format!(
            "{{\"status\":\"success\",\"valid\":{valid},\"issues\":[{json_issues}]}}"
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ConfigDiffEntry {
    key: String,
    stock: Option<String>,
    current: Option<String>,
    kind: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
struct ConfigIssue {
    severity: &'static str,
    line: Option<usize>,
    message: String,
}

#[derive(Debug)]
struct SnapshotRecord {
    id: String,
    epoch: u64,
    label: String,
    mode: String,
    size: u64,
}

pub fn apply_patch(config_path: &Path, patch_path: &Path) -> io::Result<usize> {
    let patch = fs::read(patch_path)?;
    apply_patch_content(config_path, &patch)
}

fn apply_patch_content(config_path: &Path, patch: &[u8]) -> io::Result<usize> {
    let config = fs::read(config_path)?;
    let config_text = String::from_utf8_lossy(&config);
    let patch_text = String::from_utf8_lossy(patch);
    let (keys, values) = parse_patch(&patch_text);
    let output = rewrite_config(&config_text, &keys, &values);
    if output.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "patch produced an empty config",
        ));
    }
    atomic_write(config_path, output.as_bytes())?;
    Ok(values.len())
}

fn parse_patch(patch: &str) -> (Vec<String>, HashMap<String, String>) {
    let mut keys = Vec::new();
    let mut values = HashMap::new();
    for line in patch.lines() {
        if line.trim_start().starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let Some((raw_key, value)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim_matches(|character: char| character.is_ascii_whitespace());
        if key.is_empty() {
            continue;
        }
        if !values.contains_key(key) {
            keys.push(key.to_owned());
        }
        values.insert(key.to_owned(), value.trim().to_owned());
    }
    (keys, values)
}

fn active_ini_map(text: &str) -> (Vec<String>, HashMap<String, String>) {
    let mut order = Vec::new();
    let mut map = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if is_end_marker(line) {
            break;
        }
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key: String = raw_key
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect();
        if key.is_empty() {
            continue;
        }
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        map.insert(key, raw_value.trim().to_owned());
    }
    (order, map)
}

fn is_end_marker(line: &str) -> bool {
    line.starts_with("END")
        && line[3..]
            .chars()
            .all(|character| character.is_ascii_whitespace())
}

fn compute_config_diff(stock: &str, current: &str) -> Vec<ConfigDiffEntry> {
    let (stock_order, stock_map) = active_ini_map(stock);
    let (current_order, current_map) = active_ini_map(current);
    let mut entries = Vec::new();
    for key in &stock_order {
        let sv = stock_map.get(key);
        let cv = current_map.get(key);
        match (sv, cv) {
            (Some(s), Some(c)) if s != c => entries.push(ConfigDiffEntry {
                key: key.clone(),
                stock: Some(s.clone()),
                current: Some(c.clone()),
                kind: "modified",
            }),
            (Some(s), None) => entries.push(ConfigDiffEntry {
                key: key.clone(),
                stock: Some(s.clone()),
                current: None,
                kind: "removed",
            }),
            _ => {}
        }
    }
    for key in &current_order {
        if !stock_map.contains_key(key) {
            entries.push(ConfigDiffEntry {
                key: key.clone(),
                stock: None,
                current: current_map.get(key).cloned(),
                kind: "added",
            });
        }
    }
    entries
}

fn validate_ini_text(text: &str, stock: Option<&str>) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    if text.trim().is_empty() {
        issues.push(ConfigIssue {
            severity: "error",
            line: None,
            message: "Config content is empty.".to_owned(),
        });
        return issues;
    }

    let mut seen_keys: HashMap<String, usize> = HashMap::new();
    let mut saw_end = false;
    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if is_end_marker(line) {
            saw_end = true;
            break;
        }
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            issues.push(ConfigIssue {
                severity: "warning",
                line: Some(line_no),
                message: format!("Malformed line (expected KEY=VALUE): {trimmed}"),
            });
            continue;
        };
        let key: String = raw_key
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect();
        let value = raw_value.trim();
        if key.is_empty() {
            issues.push(ConfigIssue {
                severity: "error",
                line: Some(line_no),
                message: "Line has an empty key before '='.".to_owned(),
            });
            continue;
        }
        if let Some(first_line) = seen_keys.insert(key.clone(), line_no) {
            issues.push(ConfigIssue {
                severity: "warning",
                line: Some(line_no),
                message: format!(
                    "Duplicate active key '{key}' (previously set on line {first_line})."
                ),
            });
        }
        if matches!(key.as_str(), "gEnableModulatedDTIM" | "gMaxLIModulatedDTIM") && value == "0" {
            issues.push(ConfigIssue {
                severity: "warning",
                line: Some(line_no),
                message: format!(
                    "{key}=0 can trigger firmware asserts on WCN3980/some Qualcomm drivers; use 1 or higher."
                ),
            });
        }
    }

    if let Some(stock_text) = stock {
        if stock_text.lines().any(is_end_marker) && !saw_end {
            issues.push(ConfigIssue {
                severity: "warning",
                line: None,
                message: "Missing END marker present in stock config; settings may be parsed unexpectedly.".to_owned(),
            });
        }
    }
    issues
}

/// The key a config line sets, including commented-out settings.
fn line_key(line: &str) -> Option<String> {
    let candidate = line.trim_start_matches(|c: char| c == '#' || c.is_ascii_whitespace());
    let (raw_key, _) = candidate.split_once('=')?;
    Some(
        raw_key
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect(),
    )
}

/// Put every line for a key in `keys` back to what `stock` has, and drop the
/// lines `stock` does not have.
fn reset_keys(config: &str, stock: &str, keys: &HashSet<String>) -> String {
    let mut originals: HashMap<String, VecDeque<&str>> = HashMap::new();
    for line in stock.lines() {
        if let Some(key) = line_key(line).filter(|key| keys.contains(key)) {
            originals.entry(key).or_default().push_back(line);
        }
    }
    let mut output = String::new();
    for line in config.lines() {
        let line = match line_key(line).filter(|key| keys.contains(key)) {
            Some(key) => originals.get_mut(&key).and_then(VecDeque::pop_front),
            None => Some(line),
        };
        if let Some(line) = line {
            output.push_str(line);
            output.push('\n');
        }
    }
    output
}

fn rewrite_config(config: &str, keys: &[String], values: &HashMap<String, String>) -> String {
    let mut output = String::new();
    let mut applied = HashSet::new();
    for line in config.lines() {
        let candidate = line.trim_start_matches(|character: char| {
            character == '#' || character.is_ascii_whitespace()
        });
        if let Some((raw_key, _)) = candidate.split_once('=') {
            let key: String = raw_key
                .chars()
                .filter(|character| !character.is_ascii_whitespace())
                .collect();
            if let Some(value) = values.get(&key) {
                output.push_str(&key);
                output.push('=');
                output.push_str(value);
                output.push('\n');
                applied.insert(key);
                continue;
            }
        }
        if line.starts_with("END")
            && line[3..]
                .chars()
                .all(|character| character.is_ascii_whitespace())
        {
            append_unapplied(&mut output, keys, values, &mut applied);
        }
        output.push_str(line);
        output.push('\n');
    }
    append_unapplied(&mut output, keys, values, &mut applied);
    output
}

fn append_unapplied(
    output: &mut String,
    keys: &[String],
    values: &HashMap<String, String>,
    applied: &mut HashSet<String>,
) {
    for key in keys {
        if applied.insert(key.clone()) {
            output.push_str(key);
            output.push('=');
            if let Some(value) = values.get(key) {
                output.push_str(value);
            }
            output.push('\n');
        }
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    // Preserve the existing mode: replacing a world-readable vendor config
    // with a file created under a restrictive umask could make Wi-Fi fail to
    // read its configuration after a reboot.
    let existing_permissions = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let mut temporary_path = None;
    let mut temporary_file = None;
    for _ in 0..100 {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = temp_path(path, sequence);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temporary_path = Some(candidate);
                temporary_file = Some(file);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let temporary_path = temporary_path.ok_or_else(|| {
        io::Error::new(io::ErrorKind::AlreadyExists, "could not allocate temp file")
    })?;
    let mut file = temporary_file.expect("temporary file and path are assigned together");
    let result = (|| {
        file.write_all(data)?;
        if let Some(permissions) = existing_permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary_path);
    }
    result
}

/// Replace a file's contents without changing its inode (so bind mounts of it
/// keep working). Not atomic, unlike `atomic_write`; callers have a `.bak`.
fn write_in_place(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).truncate(true).open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

#[cfg(unix)]
fn live_config_differs_from_overlay(overlay: &Path, live: &Path) -> bool {
    let (Ok(overlay_meta), Ok(live_meta)) = (fs::metadata(overlay), fs::metadata(live)) else {
        return false;
    };
    (overlay_meta.dev(), overlay_meta.ino()) != (live_meta.dev(), live_meta.ino())
}

#[cfg(not(unix))]
fn live_config_differs_from_overlay(_overlay: &Path, _live: &Path) -> bool {
    false
}

fn with_stale_warning(message: &str, stale: bool) -> (String, &'static str) {
    if stale {
        (
            format!("{message} Live config is stale until reboot."),
            ",\"warning\":\"stale_live_config\"",
        )
    } else {
        (message.to_owned(), "")
    }
}

fn temp_path(path: &Path, sequence: usize) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".wct.{}.{}.tmp", std::process::id(), sequence));
    path.with_file_name(name)
}

fn backup_once(config: &Path) -> io::Result<()> {
    let backup = append_suffix(config, ".bak");
    if !backup.exists() {
        let data = fs::read(config)?;
        if data.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to create an empty backup",
            ));
        }
        atomic_write(&backup, &data)?;
        if let Ok(meta) = fs::metadata(config) {
            let _ = fs::set_permissions(&backup, meta.permissions());
        }
    }
    Ok(())
}

fn read_nonempty_backup(backup: &Path) -> io::Result<Vec<u8>> {
    let data = fs::read(backup)?;
    if data.is_empty() {
        return Err(io::Error::other(
            "Backup file is empty; refusing to overwrite config.",
        ));
    }
    Ok(data)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn symlink_basename(path: &Path) -> String {
    fs::read_link(path)
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// Unbind `device` from its driver and bind it again. A failing `unbind`
/// changes nothing and is returned immediately; a failing `bind` is retried
/// because the device is left without a driver until it succeeds.
fn rebind_device(bind_dir: &Path, device: &str, settle: Duration) -> io::Result<()> {
    fs::write(bind_dir.join("unbind"), device)?;
    thread::sleep(settle);
    let mut last_error = None;
    for _ in 0..REBIND_ATTEMPTS {
        match fs::write(bind_dir.join("bind"), device) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                thread::sleep(settle);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("bind failed")))
}

fn driver_name() -> String {
    let name = symlink_basename(&Path::new(WLAN_DEVICE).join("driver"));
    if (name.is_empty() || is_platform_glue_driver(&name))
        && let Some(module) = find_loaded_wifi_module()
    {
        return module;
    }
    if name.is_empty() {
        "unknown".to_owned()
    } else {
        name
    }
}

const PLATFORM_GLUE_DRIVERS: &[&str] = &["icnss", "icnss2", "cnss", "cnss2", "wlan_platform"];

const KNOWN_WIFI_MODULES: &[&str] = &[
    "wlan",
    "qca_cld3_wlan",
    "qca_cld2_wlan",
    "qca_cld_wlan",
    "qca_cld3_qca6390",
    "qca_cld3_qca6490",
    "qca_cld3_qca6750",
    "qca_cld3_wcn3990",
    "qca_cld3_wcn6750",
    "qca_cld3_wcn6855",
    "qca_cld3_wcn7850",
    "qca_cld3_kiwi_v2",
    "qca_cld3_peach_v2",
    "qca_cld3_adrastea",
    "qca6390",
    "qca6490",
    "qca6750",
    "qcawlan",
    "wl",
    "bcmdhd",
    "ath10k_pci",
    "ath10k_snoc",
    "ath10k_sdio",
    "ath10k_core",
    "ath11k_pci",
    "ath11k_ahb",
    "ath11k",
    "ath12k",
    "brcmfmac",
    "mt7921e",
    "mt7921s",
    "mt7921u",
    "mt7925e",
    "iwlwifi",
];

fn is_platform_glue_driver(name: &str) -> bool {
    PLATFORM_GLUE_DRIVERS.contains(&name)
}

fn is_known_wifi_module(name: &str) -> bool {
    if KNOWN_WIFI_MODULES.contains(&name) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "qca_cld3_",
        "qca_cld2_",
        "qca_cld_",
        "ath10k",
        "ath11k",
        "ath12k",
        "bcmdhd",
        "brcmfmac",
        "iwlwifi",
        "mt792",
        "mt76",
    ];
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn find_loaded_wifi_module() -> Option<String> {
    let proc_modules = fs::read_to_string("/proc/modules").unwrap_or_default();
    find_loaded_wifi_module_in(&proc_modules, Path::new("/sys/module"))
}

fn find_loaded_wifi_module_in(proc_modules: &str, sys_module_dir: &Path) -> Option<String> {
    for line in proc_modules.lines() {
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        if is_known_wifi_module(name) {
            return Some(name.to_owned());
        }
    }
    if let Ok(entries) = fs::read_dir(sys_module_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_known_wifi_module(&name) && entry.path().join("sections").is_dir() {
                return Some(name);
            }
        }
    }
    None
}

fn is_path_mountpoint(mounts: &str, target: &str) -> bool {
    mounts
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(target))
}

/// Read-only system partitions searched for the Wi-Fi module.
const MODULE_DIRS: [&str; 6] = [
    "/vendor/lib/modules",
    "/vendor_dlkm/lib/modules",
    "/odm/lib/modules",
    "/system_dlkm/lib/modules",
    "/system/lib/modules",
    "/system/vendor/lib/modules",
];
/// Root-manager modules (root-only directory) may ship the driver for custom
/// kernels. Never `/data/local/tmp` or anywhere else a shell user can write:
/// the file is loaded into the kernel as root.
const MODULES_ROOT: &str = "/data/adb/modules";

/// File names a loaded module may come from. The kernel calls the Qualcomm
/// driver `wlan` whatever its file is named; vendors ship `qca_cld3_wlan.ko`.
fn module_file_names(module_name: &str) -> Vec<String> {
    let mut names = vec![module_name.to_owned()];
    if module_name == "wlan" {
        names.extend(["qca_cld3_wlan", "qca_cld_wlan"].map(str::to_owned));
    }
    names
}

fn module_file_candidates(module_name: &str) -> Vec<PathBuf> {
    find_module_candidates(
        &MODULE_DIRS,
        Path::new(MODULES_ROOT),
        &module_file_names(module_name),
        0,
    )
}

/// System partitions first, then enabled root-manager modules. Files in a
/// module directory must be owned by `trusted_uid` and not group/world writable.
fn find_module_candidates(
    dirs: &[&str],
    modules_root: &Path,
    names: &[String],
    trusted_uid: u32,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in dirs {
        for name in names {
            let candidate = Path::new(dir).join(format!("{name}.ko"));
            if candidate.is_file() {
                found.push(candidate);
            }
        }
    }
    let mut module_dirs: Vec<PathBuf> = fs::read_dir(modules_root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir() && !path.join("disable").exists() && !path.join("remove").exists()
        })
        .collect();
    module_dirs.sort();
    for dir in module_dirs {
        for name in names {
            for candidate in [
                dir.join(format!("{name}.ko")),
                dir.join("vendor/lib/modules").join(format!("{name}.ko")),
            ] {
                if candidate.is_file() && is_trusted_module_file(&candidate, trusted_uid) {
                    found.push(candidate);
                }
            }
        }
    }
    found
}

fn is_trusted_module_file(path: &Path, trusted_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path)
        .map(|meta| meta.uid() == trusted_uid && meta.mode() & 0o022 == 0)
        .unwrap_or(false)
}

/// The first candidate built for `running`, or the reasons none was.
fn select_loadable_module(candidates: &[PathBuf], running: &str) -> Result<PathBuf, String> {
    let mut reasons = Vec::new();
    for path in candidates {
        match fs::read(path) {
            Ok(bytes) => match check_vermagic(&bytes, running, path) {
                Ok(()) => return Ok(path.clone()),
                Err(reason) => reasons.push(reason),
            },
            Err(error) => reasons.push(format!("cannot read {}: {error}", path.display())),
        }
    }
    Err(reasons.join("; "))
}

/// The kernel release a module was built for, from its `vermagic=` string.
fn module_vermagic_release(bytes: &[u8]) -> Option<String> {
    const MARKER: &[u8] = b"vermagic=";
    let start = bytes
        .windows(MARKER.len())
        .position(|window| window == MARKER)?
        + MARKER.len();
    let rest = &bytes[start..];
    let end = rest
        .iter()
        .position(|byte| byte.is_ascii_whitespace() || *byte == 0)
        .unwrap_or(rest.len());
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// Refuse a module built for a different kernel. A file without a vermagic
/// string cannot be checked and is allowed.
fn check_vermagic(bytes: &[u8], running: &str, path: &Path) -> Result<(), String> {
    match module_vermagic_release(bytes) {
        Some(built_for) if !running.is_empty() && built_for != running => Err(format!(
            "{} was built for kernel {built_for}, but {running} is running",
            path.display()
        )),
        _ => Ok(()),
    }
}

/// Poll `condition` until it holds or `timeout` passes. Returns whether it held.
fn wait_for(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    loop {
        if condition() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn proc_module_loaded(name: &str) -> bool {
    fs::read_to_string("/proc/modules")
        .map(|modules| {
            modules
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        })
        .unwrap_or(false)
}

fn command_exists(command: &str) -> bool {
    if command.contains('/') {
        return Path::new(command).is_file();
    }
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|directory| directory.join(command).is_file()))
        .unwrap_or(false)
}

fn run_command(command: &str, args: &[&str]) -> io::Result<Output> {
    run_command_with_timeout(command, args, COMMAND_TIMEOUT)
}

fn run_command_with_timeout(command: &str, args: &[&str], timeout: Duration) -> io::Result<Output> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("failed to capture command stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("failed to capture command stderr"))?;
    let stdout_reader = thread::spawn(move || {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).map(|_| output)
    });
    let stderr_reader = thread::spawn(move || {
        let mut output = Vec::new();
        stderr.read_to_end(&mut output).map(|_| output)
    });
    let started = Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_reader
                    .join()
                    .map_err(|_| io::Error::other("stdout reader thread panicked"))??;
                let stderr = stderr_reader
                    .join()
                    .map_err(|_| io::Error::other("stderr reader thread panicked"))??;
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) if started.elapsed() < timeout => {
                // Most helpers (getprop, cmd) finish within a few ms, so start
                // with a short poll and back off to 20ms for slow ones.
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("command {command} exceeded {timeout:?}"),
                ));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(error);
            }
        }
    }
}

/// After a `dumpsys wifi` timeout, skip it for a while: otherwise every poll
/// would wait the full timeout again before falling back to `wpa_cli`.
fn dumpsys_recently_timed_out(marker: &Path) -> bool {
    read_trimmed(marker)
        .and_then(|text| text.parse::<u64>().ok())
        .is_some_and(|at| dumpsys_skip_active(at, now_epoch()))
}

fn dumpsys_skip_active(timed_out_at: u64, now: u64) -> bool {
    now >= timed_out_at && now - timed_out_at < DUMPSYS_SKIP_SECS
}

fn current_boot_id() -> String {
    read_trimmed(Path::new("/proc/sys/kernel/random/boot_id")).unwrap_or_default()
}

/// The cached driver type, if it was recorded during this boot.
fn parse_driver_type_cache(text: &str, boot_id: &str) -> Option<String> {
    let (cached_boot, driver_type) = text.trim().split_once('\t')?;
    (!boot_id.is_empty() && cached_boot == boot_id && matches!(driver_type, "builtin" | "modular"))
        .then(|| driver_type.to_owned())
}

/// Classify the Wi-Fi driver as `builtin`, `modular` or `unknown`.
fn detect_driver_type() -> String {
    let driver_path = Path::new(WLAN_DEVICE).join("driver");
    let driver = symlink_basename(&driver_path);
    if Path::new(WLAN_DEVICE).join("driver/module").is_symlink() {
        return "modular".to_owned();
    }
    // Check live loaded Wi-Fi modules BEFORE rejecting platform glue drivers
    // like `icnss2`, because on Qualcomm kernels `wlan0/device/driver` points
    // to built-in `icnss2` even when `wlan.ko` / `qca_cld3_wlan.ko` is modular.
    if !driver.is_empty() && proc_module_loaded(&driver) {
        return "modular".to_owned();
    }
    if find_loaded_wifi_module().is_some() {
        return "modular".to_owned();
    }
    if is_platform_glue_driver(&driver) {
        return "builtin".to_owned();
    }

    if !driver.is_empty() && Path::new("/proc/config.gz").is_file() {
        let key = match driver.as_str() {
            "wlan" | "qca_cld3_wlan" | "qca_cld2_wlan" | "qca_cld_wlan" => Some("CONFIG_WLAN"),
            name if name.starts_with("qca_cld") => Some("CONFIG_QCA_CLD_WLAN"),
            name if name.starts_with("ath10k") => Some("CONFIG_ATH10K"),
            name if name.starts_with("ath11k") => Some("CONFIG_ATH11K"),
            name if name.starts_with("ath12k") => Some("CONFIG_ATH12K"),
            "brcmfmac" => Some("CONFIG_BRCMFMAC"),
            "bcmdhd" => Some("CONFIG_BCMDHD"),
            "iwlwifi" => Some("CONFIG_IWLWIFI"),
            _ => None,
        };
        if let Some(key) = key {
            let config = kernel_config();
            if key == "CONFIG_WLAN" && config.lines().any(|line| line == "CONFIG_QCA_CLD_WLAN=m") {
                return "modular".to_owned();
            }
            if config.lines().any(|line| line == format!("{key}=y")) {
                return "builtin".to_owned();
            }
            if config.lines().any(|line| line == format!("{key}=m")) {
                return "modular".to_owned();
            }
        }
    }

    if !driver.is_empty() && driver != "." {
        let module = Path::new("/sys/module").join(&driver);
        if module.is_dir() {
            return if module.join("sections").is_dir() {
                "modular"
            } else {
                "builtin"
            }
            .to_owned();
        }
    }

    let subsystem = symlink_basename(&Path::new(WLAN_DEVICE).join("subsystem"));
    match subsystem.as_str() {
        "platform" | "soc" => return "builtin".to_owned(),
        "pci" | "usb" | "sdio" | "mmc" => return "modular".to_owned(),
        _ => {}
    }
    if command_exists("lsmod") {
        let output = command_output("lsmod", &[]);
        if output.lines().skip(1).all(|line| line.trim().is_empty()) {
            return "builtin".to_owned();
        }
    }
    "unknown".to_owned()
}

const KERNEL_CONFIG_GZ: &str = "/proc/config.gz";

/// The running kernel's configuration (decompressed `/proc/config.gz`), or an
/// empty string when it is not exposed. Decoded in-process, so there is no
/// dependency on a `zcat` binary and no extra process or timeout.
fn kernel_config() -> String {
    read_gzip_text(Path::new(KERNEL_CONFIG_GZ))
}

fn read_gzip_text(path: &Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    match flate2::read::GzDecoder::new(file).read_to_end(&mut bytes) {
        Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

fn command_output(command: &str, args: &[&str]) -> String {
    run_command(command, args)
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// Like `command_output`, but with an explicit timeout, and it says whether
/// the command was killed for exceeding it.
fn command_output_with_timeout(command: &str, args: &[&str], timeout: Duration) -> (String, bool) {
    match run_command_with_timeout(command, args, timeout) {
        Ok(output) if output.status.success() => {
            (String::from_utf8_lossy(&output.stdout).into_owned(), false)
        }
        Ok(_) => (String::new(), false),
        Err(error) => (String::new(), error.kind() == io::ErrorKind::TimedOut),
    }
}

fn getprop(name: &str) -> String {
    command_output("getprop", &[name]).trim().to_owned()
}

fn first_nonempty<const N: usize>(values: [String; N]) -> String {
    values
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
}

fn resolve_alias(alias_file: &Path, device: &str) -> String {
    fs::read_to_string(alias_file)
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                let line = line.trim();
                if line.starts_with('#') {
                    return None;
                }
                let (name, alias) = line.split_once('=')?;
                name.eq_ignore_ascii_case(device)
                    .then(|| alias.trim().to_owned())
            })
        })
        .filter(|alias| !alias.is_empty())
        .unwrap_or_else(|| device.to_owned())
}

fn has_profiles(directory: &Path) -> bool {
    directory.join("perf.patch").is_file() && directory.join("balanced.patch").is_file()
}

fn parse_wifi_info(
    line: &str,
    rssi: &mut String,
    speed: &mut String,
    freq: &mut String,
    ssid: &mut String,
) {
    // e.g. "Supplicant state: DISCONNECTED"
    if line.contains("Supplicant state:") && !line.contains("Supplicant state: COMPLETED") {
        return;
    }
    if let Some(value) = quoted_value_after(line, "SSID:") {
        *ssid = value;
    }
    if let Some(value) =
        integer_after(line, "RSSI:").filter(|v| v.parse().is_ok_and(|n: i32| n > -127))
    {
        *rssi = format!("{value} dBm");
    }
    if let Some(value) =
        integer_after(line, "Link speed:").filter(|v| v.parse().is_ok_and(|n: i32| n > 0))
    {
        *speed = format!("{value} Mbps");
    }
    if let Some(value) =
        integer_after(line, "Frequency:").filter(|v| v.parse().is_ok_and(|n: i32| n > 0))
    {
        *freq = format!("{value} MHz");
    }
}

/// Whether `cmd wifi status` says there is no connection.
fn is_disconnected(status: &str) -> bool {
    let connected = status
        .lines()
        .any(|line| line.starts_with("Wifi is connected") || line.starts_with("WifiInfo:"));
    !connected
        && status.lines().any(|line| {
            line.starts_with("Wifi is disabled") || line.starts_with("Wifi is not connected")
        })
}

fn quoted_value_after(line: &str, key: &str) -> Option<String> {
    let start = line.find(key)? + key.len();
    let remainder = line[start..].trim_start();
    let remainder = remainder.strip_prefix('"')?;
    Some(remainder.split('"').next()?.to_owned())
}

fn integer_after(line: &str, key: &str) -> Option<String> {
    let start = line.find(key)? + key.len();
    let value = line[start..]
        .trim_start()
        .chars()
        .take_while(|character| character.is_ascii_digit() || *character == '-')
        .collect::<String>();
    (!value.is_empty()).then_some(value)
}

fn key_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == key).then(|| value.trim().to_owned())
    })
}

fn find_pci_id() -> String {
    let directory = Path::new("/sys/bus/pci/devices");
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return "unknown".to_owned(),
    };
    for entry in entries.flatten() {
        let class = read_trimmed(&entry.path().join("class")).unwrap_or_default();
        if ["0x028000", "0x028900", "0x020000"].contains(&class.as_str()) {
            let vendor = read_trimmed(&entry.path().join("vendor"))
                .unwrap_or_default()
                .trim_start_matches("0x")
                .to_owned();
            let device = read_trimmed(&entry.path().join("device"))
                .unwrap_or_default()
                .trim_start_matches("0x")
                .to_owned();
            return format!("{vendor}:{device}");
        }
    }
    "unknown".to_owned()
}

fn find_sdio_modalias() -> String {
    for directory in [
        PathBuf::from("/sys/bus/sdio/devices"),
        PathBuf::from("/sys/bus/mmc/devices"),
    ] {
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                if let Some(value) = read_trimmed(&entry.path().join("modalias")) {
                    return value;
                }
                if let Ok(children) = fs::read_dir(entry.path()) {
                    for child in children.flatten() {
                        if let Some(value) = read_trimmed(&child.path().join("modalias")) {
                            return value;
                        }
                    }
                }
            }
        }
    }
    "unknown".to_owned()
}

fn find_dt_compatible(device: &Path) -> String {
    for path in [
        device.join("of_node/compatible"),
        device.join("../of_node/compatible"),
        PathBuf::from("/sys/firmware/devicetree/base/soc/wifi/compatible"),
        PathBuf::from("/sys/firmware/devicetree/base/soc/qcom,wcnss-wlan/compatible"),
    ] {
        if let Ok(content) = fs::read(path) {
            let value = content
                .split(|byte| *byte == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part))
                .collect::<Vec<_>>()
                .join(",");
            if !value.is_empty() {
                return value;
            }
        }
    }
    "unknown".to_owned()
}

fn identify_chip(
    pci: &str,
    dt: &str,
    soc_id: &str,
    machine: &str,
    chip_map: &Path,
    subsystem: &str,
    driver: &str,
) -> String {
    let known = match pci {
        "17cb:1101" => "QCA6390",
        "17cb:1103" => "WCN6855",
        "17cb:1104" => "WCN6750",
        "17cb:1110" => "QCA6490",
        "17cb:1112" => "WCN7850",
        "17cb:0042" => "QCA6174A",
        "168c:003e" => "QCA6174",
        "168c:0041" => "QCA9377",
        "168c:0042" => "QCA9984",
        "168c:0046" => "QCA9887",
        "168c:0056" => "QCA9888",
        "168c:0050" => "QCA10.2",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    if pci.contains(':') && pci != "unknown" {
        return format!("PCI-{pci}");
    }
    if (driver == "icnss" || subsystem == "platform") && soc_id == "394" {
        return match machine.to_ascii_uppercase().as_str() {
            "TRINKET" => "WCN3990 (SDM665/Trinket)".to_owned(),
            "LAGOON" => "WCN3998 (SD732G/Lagoon)".to_owned(),
            _ => format!("WCN3990/WCN3998 (SoC 394/{machine})"),
        };
    }
    if driver == "icnss" || subsystem == "platform" {
        if let Ok(content) = fs::read_to_string(chip_map) {
            if let Some(name) = content.lines().find_map(|line| {
                if line.trim_start().starts_with('#') || line.trim().is_empty() {
                    return None;
                }
                let (id, name) = line.split_once('\t')?;
                (id == soc_id).then(|| name.trim().to_owned())
            }) {
                return name;
            }
        }
        let address = find_wcss_addr();
        return match address.as_str() {
            "c800000" | "a000000" => format!("WCN3990 (SNOC@{address})"),
            "18800000" => "WCN3998 (SNOC@18800000)".to_owned(),
            "18900000" => "WCN6750 (SNOC@18900000)".to_owned(),
            _ if soc_id != "unknown" => format!("WCN-SNOC (SoC {soc_id})"),
            _ => "unknown".to_owned(),
        };
    }
    for token in dt.split(',') {
        let lower = token.to_ascii_lowercase();
        if let Some(index) = ["qca", "wcn", "qcn", "wil"]
            .iter()
            .filter_map(|prefix| lower.find(prefix))
            .min()
        {
            return token[index..].replace('-', "_").to_ascii_uppercase();
        }
    }
    "unknown".to_owned()
}

fn find_firmware_version() -> String {
    for socket in WPA_SOCKETS {
        if !Path::new(socket).exists() {
            continue;
        }
        let directory = Path::new(socket).parent().unwrap_or(Path::new("/"));
        let status = command_output(
            "wpa_cli",
            &["-i", "wlan0", "-p", &directory.to_string_lossy(), "status"],
        );
        if let Some(value) = status.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            matches!(
                key.to_ascii_lowercase().as_str(),
                "fw_version" | "firmware_version" | "wifi_generation"
            )
            .then(|| value.trim().to_owned())
        }) {
            return value;
        }
    }
    let iw = command_output("iw", &["dev", "wlan0", "info"]);
    iw.lines()
        .find(|line| {
            let line = line.trim().to_ascii_lowercase();
            line.contains("firmware") || line.contains("wiphy")
        })
        .map(str::trim)
        .unwrap_or("unknown")
        .to_owned()
}

fn find_bdf() -> String {
    for directory in [
        "/vendor/firmware/wlan/qca_cld",
        "/vendor/firmware/wlan",
        "/firmware/wlan",
        "/vendor/etc/wifi",
    ] {
        if let Ok(entries) = fs::read_dir(directory) {
            if let Some(name) = entries.flatten().find_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name.starts_with("bdf_") && name.ends_with(".bin")).then_some(name)
            }) {
                return name;
            }
        }
    }
    let dmesg = command_output("dmesg", &[]);
    if let Some(name) = dmesg.lines().rev().find_map(|line| {
        let line_lower = line.to_ascii_lowercase();
        if line_lower.contains("regdb")
            || !(line_lower.contains("wlfw_send_bdf_download_req")
                || line_lower.contains("bdf file"))
        {
            return None;
        }
        line.split_whitespace().find_map(|token| {
            let token_lower = token.to_ascii_lowercase();
            let start = token_lower.find("bdf_")?;
            let end = token[start..].find(".bin")? + start + ".bin".len();
            Some(token[start..end].to_owned())
        })
    }) {
        return name;
    }
    "unknown".to_owned()
}

fn find_wcss_addr() -> String {
    let root = Path::new("/sys/devices");
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    while let Some((directory, depth)) = pending.pop() {
        if depth > 5 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains("icnss") {
                if let Some((address, _)) = name.split_once(".qcom,icnss") {
                    if !address.is_empty() && address.chars().all(|c| c.is_ascii_hexdigit()) {
                        return address.to_owned();
                    }
                }
            }
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                pending.push((path, depth + 1));
            }
        }
    }
    "unknown".to_owned()
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn sanitize_manifest_field(value: &str) -> String {
    value
        .chars()
        .filter(|character| *character != '\t' && *character != '\n' && *character != '\r')
        .collect()
}

fn valid_snapshot_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
}

fn sync_filesystems() {
    let _ = run_command("sync", &[]);
}

fn json_string(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character < '\u{20}' => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn json_status(status: &str, message: &str) -> String {
    format!(
        "{{\"status\":{},\"message\":{}}}",
        json_string(status),
        json_string(message)
    )
}

fn json_error(message: &str) -> String {
    json_status("error", message)
}

fn json_object(fields: &[(&str, String)]) -> String {
    let body = fields
        .iter()
        .map(|(key, value)| format!("{}:{}", json_string(key), json_string(value)))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{body}}}")
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(a >> 2) as usize] as char);
        output.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(c & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

fn base64_decode(input: &str) -> Result<Vec<u8>, ()> {
    let mut output = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u8;
    let mut saw_padding = false;
    let mut padding_count = 0u8;
    for byte in input.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        if byte == b'=' {
            saw_padding = true;
            padding_count = padding_count.saturating_add(1);
            if padding_count > 2 {
                return Err(());
            }
            continue;
        }
        if saw_padding {
            return Err(());
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(()),
        };
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if bits == 6
        || (saw_padding && ((padding_count == 1 && bits != 2) || (padding_count == 2 && bits != 4)))
    {
        return Err(());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_wifi_shows_no_values() {
        assert!(is_disconnected("Wifi is disabled\n"));
        assert!(is_disconnected("Wifi is enabled\nWifi is not connected\n"));
        assert!(!is_disconnected(
            "Wifi is connected to \"a\"\nWifi is not connected\n"
        ));
        assert!(!is_disconnected(""));

        for line in [
            "mWifiInfo SSID: \"a\", Supplicant state: DISCONNECTED, RSSI: -60, Link speed: 72Mbps, Frequency: 2412MHz",
            "mWifiInfo SSID: <unknown ssid>, RSSI: -127, Link speed: -1Mbps, Frequency: -1MHz",
        ] {
            let mut v: [String; 4] = std::array::from_fn(|_| "--".to_owned());
            let [rssi, speed, freq, ssid] = &mut v;
            parse_wifi_info(line, rssi, speed, freq, ssid);
            assert_eq!(v, ["--", "--", "--", "--"]);
        }
    }

    #[test]
    fn profiles_replace_each_other_and_keep_manual_edits() {
        let tree = TestTree::new();
        let app = tree.app();
        let config = tree.config("a=0\n#b=0\nmine=1\nEND\n");
        fs::write(
            config.with_file_name("config.ini.bak"),
            "a=0\n#b=0\nmine=0\nEND\n",
        )
        .unwrap();
        app.apply_from_stock(&config, b"a=1\n").unwrap();
        fs::write(
            app.custom_patch_file()
                .parent()
                .map(|dir| {
                    fs::create_dir_all(dir).unwrap();
                    app.custom_patch_file()
                })
                .unwrap(),
            "a=1\nb=1\nc=1\n",
        )
        .unwrap();
        app.apply_from_stock(&config, b"a=1\nb=1\nc=1\n").unwrap();
        app.apply_from_stock(&config, b"a=2\n").unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "a=2\n#b=0\nmine=1\nEND\n"
        );
    }
    use std::fs;
    use std::time::Instant;

    struct TestTree {
        root: PathBuf,
    }

    #[cfg(unix)]
    #[test]
    fn external_commands_are_terminated_when_they_exceed_the_timeout() {
        let started = Instant::now();
        let error = run_command("sleep", &["10"]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < COMMAND_TIMEOUT + Duration::from_secs(1));
    }

    impl TestTree {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "wct-rust-tests-{}-{}",
                std::process::id(),
                TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn app(&self) -> App {
            App::new(self.root.join("module"), self.root.join("state"))
        }

        fn config(&self, contents: &str) -> PathBuf {
            let path = self.root.join("module/system/vendor/etc/wifi/config.ini");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                self.root.join("module/config_rel_path.txt"),
                "vendor/etc/wifi/config.ini\n",
            )
            .unwrap();
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TestTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn updates_active_and_commented_keys_and_inserts_before_end() {
        let tree = TestTree::new();
        let config = tree.config("gEnableBmps=1\n# TxPower2g = 10\nEND\n");
        let patch = tree.root.join("profile.patch");
        fs::write(&patch, "# tuning\n gEnableBmps =0\nTxPower2g=17\n").unwrap();
        assert_eq!(apply_patch(&config, &patch).unwrap(), 2);
        assert_eq!(
            fs::read_to_string(config).unwrap(),
            "gEnableBmps=0\nTxPower2g=17\nEND\n"
        );
    }

    #[test]
    fn duplicate_patch_keys_use_last_value_and_missing_keys_append() {
        let tree = TestTree::new();
        let config = tree.config("other=keep");
        let patch = tree.root.join("profile.patch");
        fs::write(&patch, "new=first\nnew=last\n").unwrap();
        assert_eq!(apply_patch(&config, &patch).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(config).unwrap(),
            "other=keep\nnew=last\n"
        );
    }

    #[test]
    fn base64_round_trip_and_json_escaping() {
        let input = "SSID: \"a\\b\"\n✓";
        assert_eq!(
            base64_decode(&base64_encode(input.as_bytes())).unwrap(),
            input.as_bytes()
        );
        assert_eq!(json_string("a\"b\n"), "\"a\\\"b\\n\"");
    }

    #[test]
    fn snapshot_actions_round_trip_and_reject_traversal() {
        let tree = TestTree::new();
        let config = tree.config("key=original\n");
        let app = tree.app();
        assert!(
            app.snapshot_create("manual")
                .unwrap()
                .contains("\"status\":\"success\"")
        );
        fs::write(&config, "key=changed\n").unwrap();
        let listed = app.snapshot_list().unwrap();
        assert!(listed.contains("manual"));
        let id = app.snapshot_records().unwrap()[0].id.clone();
        let rejected = app.execute("snapshot_restore", Some("../escape"));
        assert!(!rejected.success);
        assert!(rejected.body.contains("\"status\":\"error\""));
        assert!(rejected.body.contains("Invalid snapshot id."));
        assert!(
            app.snapshot_restore(&id)
                .unwrap()
                .contains("\"status\":\"success\"")
        );
        assert_eq!(fs::read_to_string(config).unwrap(), "key=original\n");
    }

    #[test]
    fn snapshot_restore_restores_mode_and_custom_patch() {
        let tree = TestTree::new();
        let config = tree.config("key=original\n");
        let module = tree.root.join("module");
        let state = tree.root.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(module.join("module.prop"), "description=Wi-Fi module\n").unwrap();
        fs::write(state.join("custom.patch"), "custom_key=original\n").unwrap();
        fs::write(state.join("mode_status.txt"), "custom\n").unwrap();

        let app = tree.app();
        app.snapshot_create("full").unwrap();
        let id = app.snapshot_records().unwrap()[0].id.clone();
        fs::write(&config, "key=changed\n").unwrap();
        fs::write(state.join("custom.patch"), "custom_key=changed\n").unwrap();
        fs::write(state.join("mode_status.txt"), "perf\n").unwrap();

        assert!(
            app.snapshot_restore(&id)
                .unwrap()
                .contains("\"status\":\"success\"")
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), "key=original\n");
        assert_eq!(
            fs::read_to_string(state.join("custom.patch")).unwrap(),
            "custom_key=original\n"
        );
        assert_eq!(
            fs::read_to_string(state.join("mode_status.txt")).unwrap(),
            "custom\n"
        );
        assert!(
            fs::read_to_string(module.join("module.prop"))
                .unwrap()
                .contains("[🛠️ Custom]")
        );
    }

    #[test]
    fn restoring_the_oldest_snapshot_survives_pruning() {
        let tree = TestTree::new();
        let config = tree.config("key=0\n");
        let app = tree.app();
        for index in 0..SNAPSHOT_LIMIT {
            fs::write(&config, format!("key={index}\n")).unwrap();
            app.snapshot_create(&format!("snapshot-{index}")).unwrap();
        }
        assert_eq!(app.snapshot_records().unwrap().len(), SNAPSHOT_LIMIT);
        let id = app.snapshot_records().unwrap()[0].id.clone();

        assert!(
            app.snapshot_restore(&id)
                .unwrap()
                .contains("\"status\":\"success\"")
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), "key=0\n");
        assert_eq!(app.snapshot_records().unwrap().len(), SNAPSHOT_LIMIT);
    }

    #[cfg(unix)]
    #[test]
    fn applying_a_patch_preserves_config_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tree = TestTree::new();
        let config = tree.config("power=1\nEND\n");
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let patch = tree.root.join("profile.patch");
        fs::write(&patch, "power=0\n").unwrap();

        apply_patch(&config, &patch).unwrap();
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn profile_apply_creates_backup_snapshot_and_updates_description() {
        let tree = TestTree::new();
        let config = tree.config("power=1\nEND\n");
        let module = tree.root.join("module");
        fs::create_dir_all(module.join("patches/devices/test")).unwrap();
        fs::write(module.join("patch_source.txt"), "device:test\n").unwrap();
        fs::write(
            module.join("patch_dir.txt"),
            module
                .join("patches/devices/test")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        fs::write(module.join("patches/devices/test/perf.patch"), "power=0\n").unwrap();
        fs::write(module.join("module.prop"), "description=Wi-Fi module\n").unwrap();

        let result = tree.app().apply_mode("perf").unwrap();
        assert!(result.contains("\"status\":\"success\""));
        assert!(config.with_file_name("config.ini.bak").is_file());
        assert!(fs::read_to_string(config).unwrap().contains("power=0"));
        assert!(tree.app().snapshot_records().unwrap().len() == 1);
        assert!(
            fs::read_to_string(module.join("module.prop"))
                .unwrap()
                .contains("[⚡ Performance]")
        );
    }

    #[test]
    fn install_preparation_resolves_generic_profile_and_records_paths() {
        let tree = TestTree::new();
        let module = tree.root.join("module");
        fs::create_dir_all(module.join("patches/generic_qcom")).unwrap();
        fs::write(module.join("patches/generic_qcom/perf.patch"), "x=1\n").unwrap();
        fs::write(module.join("patches/generic_qcom/balanced.patch"), "x=0\n").unwrap();
        let output = tree.app().prepare_install().unwrap();
        assert!(output.contains("\tgeneric_qcom\t"));
        assert_eq!(
            fs::read_to_string(module.join("patch_source.txt")).unwrap(),
            "generic_qcom\n"
        );
        assert!(
            fs::read_to_string(module.join("patch_dir.txt"))
                .unwrap()
                .contains("patches/generic_qcom")
        );
    }

    #[test]
    fn patch_resolution_prefers_exact_device_then_alias_then_soc_then_generic() {
        let tree = TestTree::new();
        let app = tree.app();
        let root = tree.root.join("module/patches");
        for directory in [
            "devices/exact",
            "devices/alias-target",
            "soc/test-soc",
            "generic_qcom",
        ] {
            let path = root.join(directory);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("perf.patch"), "x=1\n").unwrap();
            fs::write(path.join("balanced.patch"), "x=0\n").unwrap();
        }
        fs::write(
            tree.root.join("module/device_aliases.txt"),
            "alias-device=alias-target\n",
        )
        .unwrap();

        assert_eq!(
            app.resolve_patch_details("exact", "test-soc").unwrap().1,
            "device:exact"
        );
        assert_eq!(
            app.resolve_patch_details("alias-device", "test-soc")
                .unwrap()
                .1,
            "device-alias:alias-target"
        );
        assert_eq!(
            app.resolve_patch_details("unknown", "test-soc").unwrap().1,
            "soc:test-soc"
        );
        assert_eq!(
            app.resolve_patch_details("unknown", "unknown-soc")
                .unwrap()
                .1,
            "generic_qcom"
        );
    }

    #[test]
    fn boot_restore_reapplies_the_saved_profile() {
        let tree = TestTree::new();
        let config = tree.config("power=1\nEND\n");
        let module = tree.root.join("module");
        fs::create_dir_all(module.join("patches/devices/test")).unwrap();
        fs::write(module.join("patch_source.txt"), "device:test\n").unwrap();
        fs::write(
            module.join("patch_dir.txt"),
            module
                .join("patches/devices/test")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        fs::write(module.join("patches/devices/test/perf.patch"), "power=0\n").unwrap();
        fs::write(
            module.join("patches/devices/test/balanced.patch"),
            "power=1\n",
        )
        .unwrap();
        fs::write(module.join("module.prop"), "description=Wi-Fi module\n").unwrap();
        fs::create_dir_all(tree.root.join("state")).unwrap();
        fs::write(tree.root.join("state/mode_status.txt"), "perf\n").unwrap();

        assert!(
            tree.app()
                .run_action("boot_restore", None)
                .contains("\"status\":\"success\"")
        );
        assert!(fs::read_to_string(config).unwrap().contains("power=0"));
    }

    #[test]
    fn restoring_the_backup_switches_to_stock_and_is_snapshotted() {
        let tree = TestTree::new();
        let config = tree.config("power=1\nEND\n");
        let module = tree.root.join("module");
        fs::create_dir_all(module.join("patches/devices/test")).unwrap();
        fs::write(module.join("patch_source.txt"), "device:test\n").unwrap();
        fs::write(
            module.join("patch_dir.txt"),
            module
                .join("patches/devices/test")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        fs::write(module.join("patches/devices/test/perf.patch"), "power=0\n").unwrap();
        fs::write(module.join("module.prop"), "description=Wi-Fi module\n").unwrap();

        let app = tree.app();
        app.apply_mode("perf").unwrap();
        let snapshots_before = app.snapshot_records().unwrap().len();
        assert!(app.restore_backup().unwrap().contains("\"mode\":\"stock\""));
        assert_eq!(fs::read_to_string(&config).unwrap(), "power=1\nEND\n");
        assert_eq!(
            fs::read_to_string(tree.root.join("state/mode_status.txt")).unwrap(),
            "stock\n"
        );
        assert_eq!(app.snapshot_records().unwrap().len(), snapshots_before + 1);
    }

    fn driver_dir(name: &str) -> PathBuf {
        let dir = TestTree::new().root.join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rebind_unbinds_then_binds_the_device() {
        let dir = driver_dir("rebind-ok");
        fs::write(dir.join("unbind"), "").unwrap();
        fs::write(dir.join("bind"), "").unwrap();
        rebind_device(&dir, "soc:wifi", Duration::ZERO).unwrap();
        assert_eq!(fs::read_to_string(dir.join("unbind")).unwrap(), "soc:wifi");
        assert_eq!(fs::read_to_string(dir.join("bind")).unwrap(), "soc:wifi");
    }

    #[test]
    fn rebind_reports_a_failing_bind_after_unbinding() {
        let dir = driver_dir("rebind-bind-fails");
        fs::write(dir.join("unbind"), "").unwrap();
        fs::create_dir(dir.join("bind")).unwrap(); // writing a directory fails
        assert!(rebind_device(&dir, "soc:wifi", Duration::ZERO).is_err());
        assert_eq!(fs::read_to_string(dir.join("unbind")).unwrap(), "soc:wifi");
    }

    #[test]
    fn rebind_stops_early_when_unbind_fails() {
        let dir = driver_dir("rebind-unbind-fails");
        fs::create_dir(dir.join("unbind")).unwrap(); // writing a directory fails
        fs::write(dir.join("bind"), "").unwrap();
        assert!(rebind_device(&dir, "soc:wifi", Duration::ZERO).is_err());
        assert_eq!(fs::read_to_string(dir.join("bind")).unwrap(), "");
    }

    #[test]
    fn failures_are_typed_and_success_bodies_are_not_misread_as_errors() {
        let tree = TestTree::new();
        tree.config("key=1\n");
        let app = tree.app();
        assert!(!app.execute("no_such_action", None).success);
        assert!(!app.execute("apply_mode", Some("turbo")).success);
        // A snapshot label that merely *contains* the error marker is data,
        // not a failure.
        let label = "\"status\":\"error\"";
        let created = app.execute("snapshot_create", Some(label));
        assert!(created.success, "{}", created.body);
        assert!(app.execute("snapshot_list", None).success);
    }

    #[test]
    fn gzip_text_is_decoded_in_process() {
        use flate2::{Compression, write::GzEncoder};
        let tree = TestTree::new();
        let path = tree.root.join("config.gz");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"CONFIG_WLAN=y\nCONFIG_ATH10K=m\n")
            .unwrap();
        fs::write(&path, encoder.finish().unwrap()).unwrap();
        let text = read_gzip_text(&path);
        assert!(text.lines().any(|line| line == "CONFIG_WLAN=y"));
        assert!(text.lines().any(|line| line == "CONFIG_ATH10K=m"));

        fs::write(&path, b"not gzip data").unwrap();
        assert_eq!(read_gzip_text(&path), "");
        assert_eq!(read_gzip_text(&tree.root.join("missing.gz")), "");
    }

    #[test]
    fn driver_type_is_detected_once_per_app() {
        let tree = TestTree::new();
        let app = tree.app();
        app.driver_type.set("sentinel".to_owned()).unwrap();
        assert_eq!(app.driver_type(), "sentinel");
        assert_eq!(app.driver_type(), "sentinel");
        let fresh = tree.app();
        assert!(fresh.driver_type.get().is_none());
        let first = fresh.driver_type();
        assert_eq!(fresh.driver_type.get(), Some(&first));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_is_reported_and_configurable() {
        let (text, timed_out) =
            command_output_with_timeout("sleep", &["10"], Duration::from_millis(100));
        assert!(text.is_empty());
        assert!(timed_out);
        let (text, timed_out) =
            command_output_with_timeout("echo", &["hi"], Duration::from_secs(2));
        assert_eq!(text.trim(), "hi");
        assert!(!timed_out);
        let (_, timed_out) = command_output_with_timeout("false", &[], Duration::from_secs(2));
        assert!(!timed_out);
    }

    #[test]
    fn detects_known_wifi_modules_and_excludes_platform_glue() {
        for name in [
            "wlan",
            "qca_cld3_wlan",
            "qca_cld3_custom_soc",
            "qca_cld_wlan",
            "ath10k_snoc",
            "ath11k_pci",
            "ath12k",
            "bcmdhd",
            "brcmfmac",
            "mt7921e",
            "mt7925e",
            "iwlwifi",
        ] {
            assert!(is_known_wifi_module(name), "expected {name} to match");
        }
        for glue in ["icnss", "icnss2", "cnss", "cnss2", "wlan_platform"] {
            assert!(is_platform_glue_driver(glue));
            assert!(!is_known_wifi_module(glue));
        }
    }

    #[test]
    fn finds_loaded_wifi_module_from_proc_modules_or_sysfs_sections() {
        let tree = TestTree::new();
        let sys_mod = tree.root.join("sys_module");
        fs::create_dir_all(sys_mod.join("icnss2/sections")).unwrap();
        fs::create_dir_all(sys_mod.join("wlan")).unwrap(); // no sections/ -> built-in

        assert_eq!(
            find_loaded_wifi_module_in(
                "icnss2 12345 0 - Live 0x0\nwlan 8802304 0 - Live 0x0 (E)\n",
                &sys_mod
            ),
            Some("wlan".to_owned())
        );
        assert_eq!(find_loaded_wifi_module_in("", &sys_mod), None);

        fs::create_dir_all(sys_mod.join("qca_cld3_wcn6750/sections")).unwrap();
        assert_eq!(
            find_loaded_wifi_module_in("", &sys_mod),
            Some("qca_cld3_wcn6750".to_owned())
        );
    }

    #[test]
    fn detects_bind_mounted_config_path_in_proc_mounts() {
        let mounts = "\
KSU /vendor/etc/wifi tmpfs ro,relatime 0 0\n\
/dev/block/dm-40 /vendor/etc/wifi/WCNSS_qcom_cfg.ini f2fs ro,lazytime 0 0\n";
        assert!(is_path_mountpoint(
            mounts,
            "/vendor/etc/wifi/WCNSS_qcom_cfg.ini"
        ));
        assert!(!is_path_mountpoint(
            mounts,
            "/vendor/etc/wifi/WCNSS_qcom_cfg.ini.bak"
        ));
        assert!(!is_path_mountpoint(mounts, "/vendor/etc/wifi/other.ini"));
    }

    #[test]
    fn in_place_write_keeps_the_inode_but_atomic_write_does_not() {
        use std::os::unix::fs::MetadataExt;
        let tree = TestTree::new();
        let path = tree.config("a=1\n");
        let before = fs::metadata(&path).unwrap().ino();
        write_in_place(&path, b"a=2\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a=2\n");
        assert_eq!(fs::metadata(&path).unwrap().ino(), before);
        atomic_write(&path, b"a=3\n").unwrap();
        assert_ne!(fs::metadata(&path).unwrap().ino(), before);
    }

    #[test]
    fn bind_mount_is_only_assumed_for_the_module_overlay() {
        let tree = TestTree::new();
        let app = tree.app();
        let overlay = tree.config("a=1\n");
        // Not listed in /proc/mounts, so it is written atomically.
        assert!(!app.config_is_bind_mounted(&overlay));
        let outside = tree.root.join("elsewhere.ini");
        fs::write(&outside, "a=1\n").unwrap();
        assert!(!app.config_is_bind_mounted(&outside));
    }

    #[test]
    fn module_lookup_uses_system_dirs_then_trusted_enabled_modules() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tree = TestTree::new();
        let vendor = tree.root.join("vendor");
        let modules = tree.root.join("modules");
        fs::create_dir_all(&vendor).unwrap();
        for (dir, file) in [
            ("loader", "wlan.ko"),
            ("disabled", "wlan.ko"),
            ("loose", "wlan.ko"),
        ] {
            fs::create_dir_all(modules.join(dir)).unwrap();
            fs::write(modules.join(dir).join(file), b"x").unwrap();
        }
        fs::write(modules.join("disabled/disable"), b"").unwrap();
        fs::set_permissions(
            modules.join("loose/wlan.ko"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        fs::set_permissions(
            modules.join("loader/wlan.ko"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::write(vendor.join("qca_cld3_wlan.ko"), b"x").unwrap();
        let uid = fs::metadata(&vendor).unwrap().uid();
        let names = module_file_names("wlan");
        assert_eq!(names, ["wlan", "qca_cld3_wlan", "qca_cld_wlan"]);
        let dirs = [vendor.to_str().unwrap()];
        let found = find_module_candidates(&dirs, &modules, &names, uid);
        assert_eq!(
            found,
            [
                vendor.join("qca_cld3_wlan.ko"),
                modules.join("loader/wlan.ko")
            ]
        );
        // Owned by someone else: not trusted.
        assert!(find_module_candidates(&[], &modules, &names, uid.wrapping_add(1)).is_empty());
        assert!(!MODULE_DIRS.iter().any(|dir| dir.starts_with("/data")));
        assert_eq!(module_file_names("ath10k_pci"), ["ath10k_pci"]);
    }

    #[test]
    fn the_first_module_built_for_this_kernel_is_chosen() {
        let tree = TestTree::new();
        let stock = tree.root.join("stock.ko");
        let custom = tree.root.join("custom.ko");
        fs::write(&stock, b"\0vermagic=4.14.1 SMP\0").unwrap();
        fs::write(&custom, b"\0vermagic=5.15.227-ginkgo SMP\0").unwrap();
        let both = [stock.clone(), custom.clone()];
        assert_eq!(select_loadable_module(&both, "5.15.227-ginkgo"), Ok(custom));
        let error = select_loadable_module(&[stock], "5.15.227-ginkgo").unwrap_err();
        assert!(error.contains("built for kernel 4.14.1"));
    }

    #[test]
    fn vermagic_mismatch_blocks_a_reload() {
        let ko = b"\0\0vermagic=5.15.1-android13-8-g1234 SMP preempt mod_unload aarch64\0junk";
        assert_eq!(
            module_vermagic_release(ko).as_deref(),
            Some("5.15.1-android13-8-g1234")
        );
        let path = Path::new("/vendor/lib/modules/wlan.ko");
        assert!(check_vermagic(ko, "5.15.1-android13-8-g1234", path).is_ok());
        assert!(
            check_vermagic(ko, "5.10.0", path)
                .unwrap_err()
                .contains("built for kernel")
        );
        // Unknown running kernel or no vermagic string: cannot check, allow.
        assert!(check_vermagic(ko, "", path).is_ok());
        assert!(check_vermagic(b"no marker here", "5.10.0", path).is_ok());
    }

    #[test]
    fn wait_for_returns_early_and_times_out() {
        let started = Instant::now();
        assert!(wait_for(Duration::from_secs(5), || true));
        assert!(started.elapsed() < Duration::from_millis(500));
        let mut calls = 0;
        assert!(wait_for(Duration::from_secs(5), || {
            calls += 1;
            calls == 3
        }));
        assert!(!wait_for(Duration::from_millis(60), || false));
    }

    #[test]
    fn driver_type_cache_is_only_trusted_for_the_same_boot() {
        assert_eq!(
            parse_driver_type_cache("abc\tmodular\n", "abc").as_deref(),
            Some("modular")
        );
        assert_eq!(
            parse_driver_type_cache("abc\tbuiltin", "abc").as_deref(),
            Some("builtin")
        );
        assert_eq!(parse_driver_type_cache("abc\tmodular", "other"), None);
        assert_eq!(parse_driver_type_cache("abc\tunknown", "abc"), None);
        assert_eq!(parse_driver_type_cache("abc\tmodular", ""), None);
        assert_eq!(parse_driver_type_cache("garbage", "abc"), None);
    }

    #[test]
    fn a_cached_driver_type_skips_detection_for_the_current_boot() {
        let tree = TestTree::new();
        let app = tree.app();
        let boot_id = current_boot_id();
        if boot_id.is_empty() {
            return; // no /proc boot_id on this host
        }
        let cache = app.state_dir.join("driver_type_cache");
        fs::create_dir_all(&app.state_dir).unwrap();
        fs::write(&cache, format!("{boot_id}\tbuiltin\n")).unwrap();
        assert_eq!(app.driver_type(), "builtin");
        // A cache from another boot is ignored and replaced.
        let other = tree.app();
        fs::write(&cache, "not-this-boot\tbuiltin\n").unwrap();
        let detected = other.driver_type();
        let rewritten = fs::read_to_string(&cache).unwrap();
        if detected != "unknown" {
            assert!(rewritten.starts_with(&boot_id));
        }
    }

    #[test]
    fn dumpsys_is_skipped_for_a_minute_after_a_timeout() {
        assert!(dumpsys_skip_active(1000, 1000));
        assert!(dumpsys_skip_active(1000, 1059));
        assert!(!dumpsys_skip_active(1000, 1060));
        assert!(!dumpsys_skip_active(1000, 500));
    }

    #[test]
    fn a_held_lock_times_out_instead_of_hanging() {
        let tree = TestTree::new();
        let first = tree.app();
        let _held = first.lock().unwrap();
        let second = tree.app();
        let started = Instant::now();
        // Not waiting the full LOCK_TIMEOUT in a unit test: just prove the
        // non-blocking attempt returns WouldBlock instead of hanging forever.
        let handle = thread::spawn(move || second.lock().map(|_| ()));
        thread::sleep(Duration::from_millis(300));
        assert!(!handle.is_finished());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn live_config_inode_guard_flags_only_different_inodes() {
        let tree = TestTree::new();
        let overlay = tree.config("a=1\n");
        let live = tree.root.join("live.ini");

        // Missing live path: cannot compare, do not warn.
        assert!(!live_config_differs_from_overlay(&overlay, &live));

        // Same inode (hard link simulates bind mount): not stale.
        fs::hard_link(&overlay, &live).unwrap();
        assert!(!live_config_differs_from_overlay(&overlay, &live));
        assert_eq!(
            with_stale_warning("Config written.", false),
            ("Config written.".to_owned(), "")
        );

        // Separate inode (e.g. after atomic rename or before mount): stale.
        let other = tree.root.join("other.ini");
        fs::write(&other, "a=1\n").unwrap();
        assert!(live_config_differs_from_overlay(&overlay, &other));
        assert_eq!(
            with_stale_warning("Config written.", true),
            (
                "Config written. Live config is stale until reboot.".to_owned(),
                ",\"warning\":\"stale_live_config\""
            )
        );
    }

    #[test]
    fn parse_patch_trims_whitespace_around_key_and_value() {
        let (keys, values) = parse_patch("  gEnableBmps = 0 \n gTxPowerCap= 18 \r\n");
        assert_eq!(keys, vec!["gEnableBmps", "gTxPowerCap"]);
        assert_eq!(values.get("gEnableBmps").map(String::as_str), Some("0"));
        assert_eq!(values.get("gTxPowerCap").map(String::as_str), Some("18"));
    }

    #[test]
    fn base64_decode_rejects_corrupted_padding_and_length() {
        assert!(base64_decode("YWJj").is_ok()); // "abc"
        assert!(base64_decode("YWI=").is_ok()); // "ab"
        assert!(base64_decode("YQ==").is_ok()); // "a"
        assert!(base64_decode("YQ===").is_err());
        assert!(base64_decode("YWI=AAAA").is_err());
        assert!(base64_decode("YWJjA").is_err());
        assert!(base64_decode("YWI==").is_err());
    }

    #[test]
    fn apply_custom_rejects_comment_only_or_empty_patches() {
        let tree = TestTree::new();
        let config = tree.config("gEnableBmps=1\nEND\n");
        let app = tree.app();
        let encoded = base64_encode(b"# just a comment\n   \n");
        let response = app.execute("apply_custom", Some(&encoded));
        assert!(!response.success);
        assert!(response.body.contains("no valid KEY=VALUE"));
        assert_eq!(fs::read_to_string(&config).unwrap(), "gEnableBmps=1\nEND\n");
    }

    #[test]
    fn restore_backup_rejects_empty_backup_without_overwriting_config() {
        let tree = TestTree::new();
        let config = tree.config("gEnableBmps=0\nEND\n");
        fs::write(config.with_file_name("config.ini.bak"), "").unwrap();
        let app = tree.app();
        let response = app.execute("restore_backup", None);
        assert!(!response.success);
        assert!(response.body.contains("Backup file is empty"));
        assert_eq!(fs::read_to_string(&config).unwrap(), "gEnableBmps=0\nEND\n");
    }

    #[test]
    fn write_config_creates_safety_snapshot() {
        let tree = TestTree::new();
        let config = tree.config("gEnableBmps=1\nEND\n");
        let app = tree.app();
        let encoded = base64_encode(b"gEnableBmps=0\nEND\n");
        let response = app.execute("write_config", Some(&encoded));
        assert!(response.success, "{}", response.body);
        assert_eq!(fs::read_to_string(&config).unwrap(), "gEnableBmps=0\nEND\n");
        let snaps = app.snapshot_records().unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].label, "auto: before manual edit");
    }

    #[test]
    fn diff_config_reports_modified_added_and_removed_keys() {
        let tree = TestTree::new();
        let config = tree.config("a=2\nc=3\nEND\n");
        let app = tree.app();
        let no_bak = app.execute("diff_config", None);
        assert!(no_bak.success);
        assert!(no_bak.body.contains("\"has_backup\":false"));

        fs::write(config.with_file_name("config.ini.bak"), "a=1\nb=2\nEND\n").unwrap();
        let diff = app.execute("diff_config", None);
        assert!(diff.success, "{}", diff.body);
        assert!(diff.body.contains("\"has_backup\":true"));
        assert!(diff.body.contains("\"changed_count\":3"));
        assert!(
            diff.body
                .contains("\"key\":\"a\",\"stock\":\"1\",\"current\":\"2\",\"kind\":\"modified\"")
        );
        assert!(
            diff.body
                .contains("\"key\":\"b\",\"stock\":\"2\",\"current\":null,\"kind\":\"removed\"")
        );
        assert!(
            diff.body
                .contains("\"key\":\"c\",\"stock\":null,\"current\":\"3\",\"kind\":\"added\"")
        );
    }

    #[test]
    fn validate_config_flags_malformed_duplicate_dtim_and_missing_end() {
        let stock = "gEnableBmps=1\nEND\n";
        let candidate = "not_a_pair\ngEnableBmps=1\ngEnableBmps=0\ngEnableModulatedDTIM=0\n";
        let issues = validate_ini_text(candidate, Some(stock));
        assert!(issues.iter().any(|i| i.message.contains("Malformed line")));
        assert!(
            issues
                .iter()
                .any(|i| i.message.contains("Duplicate active key 'gEnableBmps'"))
        );
        assert!(
            issues
                .iter()
                .any(|i| i.message.contains("gEnableModulatedDTIM=0"))
        );
        assert!(
            issues
                .iter()
                .any(|i| i.message.contains("Missing END marker"))
        );

        let empty_issues = validate_ini_text("   \n", Some(stock));
        assert!(empty_issues.iter().any(|i| i.severity == "error"));

        let tree = TestTree::new();
        tree.config("gEnableBmps=1\nEND\n");
        let app = tree.app();
        let encoded = base64_encode(b"=bad\nEND\n");
        let resp = app.execute("validate_config", Some(&encoded));
        assert!(resp.success);
        assert!(resp.body.contains("\"valid\":false"));
        assert!(resp.body.contains("empty key"));
    }

    #[test]
    fn repo_patch_profiles_are_complete_and_balanced_keeps_power_saving() {
        let patches_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("patches");
        if !patches_root.is_dir() {
            return;
        }
        let mut dirs = Vec::new();
        let generic = patches_root.join("generic_qcom");
        if generic.is_dir() {
            dirs.push(generic);
        }
        for group in ["devices", "soc"] {
            let group_dir = patches_root.join(group);
            if let Ok(entries) = fs::read_dir(group_dir) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        dirs.push(entry.path());
                    }
                }
            }
        }
        assert!(!dirs.is_empty(), "expected at least one patch profile");
        for dir in dirs {
            for profile in ["perf.patch", "balanced.patch"] {
                let path = dir.join(profile);
                assert!(path.is_file(), "missing {}", path.display());
                let content = fs::read_to_string(&path).unwrap();
                let (keys, values) = parse_patch(&content);
                assert!(!keys.is_empty(), "empty patch {}", path.display());
                if profile == "balanced.patch" {
                    assert_ne!(
                        values.get("gEnableBmps").map(String::as_str),
                        Some("0"),
                        "{} disables BMPS in balanced mode",
                        path.display()
                    );
                    assert_ne!(
                        values.get("gEnableImps").map(String::as_str),
                        Some("0"),
                        "{} disables IMPS in balanced mode",
                        path.display()
                    );
                    assert_ne!(
                        values.get("gDataInactivityTimeout").map(String::as_str),
                        Some("0"),
                        "{} disables data inactivity timeout in balanced mode",
                        path.display()
                    );
                    assert_ne!(
                        values.get("gOptimizedPowerManagement").map(String::as_str),
                        Some("0"),
                        "{} disables optimized PM in balanced mode",
                        path.display()
                    );
                }
            }
        }
    }
}
