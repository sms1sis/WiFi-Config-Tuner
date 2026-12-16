use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    match (
        arguments.next(),
        arguments.next(),
        arguments.next(),
        arguments.next(),
    ) {
        (Some(command), Some(config), Some(patch), None) if command == "apply-patch" => {
            match wifi_config_tuner::apply_patch(Path::new(&config), Path::new(&patch)) {
                Ok(count) => {
                    println!("{count}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("wct-backend: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("usage: wct-backend apply-patch <config> <patch>");
            ExitCode::FAILURE
        }
    }
}
