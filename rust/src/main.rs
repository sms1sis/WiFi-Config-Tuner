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

    let app = match wifi_config_tuner::App::from_environment() {
        Ok(app) => app,
        Err(error) => {
            eprintln!("wct-backend: cannot locate module directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let response = app.execute(&action, argument.as_deref());
    println!("{}", response.body);
    if response.success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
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
    // SAFETY: called first thing in `main`, before any thread is spawned, so
    // nothing can be reading the environment concurrently.
    unsafe { std::env::set_var("PATH", paths.join(":")) };
}
