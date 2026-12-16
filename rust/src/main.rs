use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    configure_android_path();
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let Some(action) = arguments.first() else {
        eprintln!("usage: wct-backend <action> [argument]");
        return ExitCode::FAILURE;
    };
    let action = action.to_string_lossy();
    if action == "apply-patch" {
        if arguments.len() != 3 {
            eprintln!("usage: wct-backend apply-patch <config> <patch>");
            return ExitCode::FAILURE;
        }

        return match wifi_config_tuner::apply_patch(
            Path::new(&arguments[1]),
            Path::new(&arguments[2]),
        ) {
            Ok(count) => {
                println!("{count}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("wct-backend: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if arguments.len() > 2 {
        eprintln!("wct-backend: unexpected extra argument");
        return ExitCode::FAILURE;
    }
    let argument = arguments
        .get(1)
        .map(|value| value.to_string_lossy().into_owned());

    let module_dir = std::env::var_os("WCT_MODDIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
        })
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    let state_dir = std::env::var_os("WCT_STATE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new("/data/adb/wcs").to_path_buf());
    let app = wifi_config_tuner::App::new(module_dir, state_dir);
    let response = app.run_action(&action, argument.as_deref());
    let failed = response.contains("\"status\":\"error\"");
    println!("{response}");
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn configure_android_path() {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![
        "/data/adb/ap/bin".to_owned(),
        "/data/adb/ksu/bin".to_owned(),
        "/system/bin".to_owned(),
        "/system/xbin".to_owned(),
        "/vendor/bin".to_owned(),
    ];
    paths.extend(std::env::split_paths(&existing).map(|path| path.to_string_lossy().into_owned()));
    std::env::set_var("PATH", paths.join(":"));
}
