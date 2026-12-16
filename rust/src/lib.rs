use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_FILE_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// Applies a KEY=VALUE patch to a Wi-Fi config and atomically replaces it.
///
/// Existing active and commented-out keys are updated in place. Missing keys
/// are inserted before `END`, or appended when the config has no END marker.
/// The returned count is the number of distinct keys in the patch.
pub fn apply_patch(config_path: &Path, patch_path: &Path) -> io::Result<usize> {
    let config = fs::read_to_string(config_path)?;
    let patch = fs::read_to_string(patch_path)?;
    let (keys, values) = parse_patch(&patch);
    let output = rewrite_config(&config, &keys, &values);

    if output.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "patch produced an empty config",
        ));
    }

    let mut temporary_path = None;
    let mut temporary_file = None;
    for _ in 0..100 {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = temporary_path_for(config_path, sequence);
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
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a temporary config file",
        )
    })?;
    let mut temporary_file =
        temporary_file.expect("temporary path and file are allocated together");

    let result = (|| {
        temporary_file.write_all(output.as_bytes())?;
        temporary_file.sync_all()?;
        drop(temporary_file);
        fs::rename(&temporary_path, config_path)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result?;

    Ok(values.len())
}

fn temporary_path_for(config_path: &Path, sequence: usize) -> PathBuf {
    let mut name = config_path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".wct.{}.{}.tmp", std::process::id(), sequence));
    config_path.with_file_name(name)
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
        values.insert(key.to_owned(), value.to_owned());
    }

    (keys, values)
}

fn rewrite_config(config: &str, keys: &[String], values: &HashMap<String, String>) -> String {
    let mut output = String::new();
    let mut applied = HashSet::<String>::new();

    for line in config.lines() {
        let candidate = line.trim_start_matches(|character: char| {
            character == '#' || character.is_ascii_whitespace()
        });
        if let Some((raw_key, _)) = candidate.split_once('=') {
            let key: String = raw_key
                .chars()
                .filter(|character| !character.is_ascii_whitespace())
                .collect();
            if let Some((stored_key, value)) = values.get_key_value(&key) {
                output.push_str(&key);
                output.push('=');
                output.push_str(value);
                output.push('\n');
                applied.insert(stored_key.clone());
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
        if !applied.contains(key) {
            output.push_str(key);
            output.push('=');
            if let Some(value) = values.get(key) {
                output.push_str(value);
            }
            output.push('\n');
            applied.insert(key.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::apply_patch;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_DIR_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

    struct TestFiles {
        directory: PathBuf,
        config: PathBuf,
        patch: PathBuf,
    }

    impl TestFiles {
        fn new(config: &str, patch: &str) -> Self {
            let sequence = TEST_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "wifi-config-tuner-test-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&directory).unwrap();
            let config_path = directory.join("config.ini");
            let patch_path = directory.join("profile.patch");
            fs::write(&config_path, config).unwrap();
            fs::write(&patch_path, patch).unwrap();
            Self {
                directory,
                config: config_path,
                patch: patch_path,
            }
        }

        fn result(&self) -> String {
            fs::read_to_string(&self.config).unwrap()
        }
    }

    impl Drop for TestFiles {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.directory).unwrap();
        }
    }

    #[test]
    fn updates_active_and_commented_keys_and_inserts_before_end() {
        let files = TestFiles::new(
            "gEnableBmps=1\n# TxPower2g = 10\nEND\n",
            "# tuning\n gEnableBmps =0\nTxPower2g=17\n",
        );

        assert_eq!(apply_patch(&files.config, &files.patch).unwrap(), 2);
        assert_eq!(files.result(), "gEnableBmps=0\nTxPower2g=17\nEND\n");
    }

    #[test]
    fn appends_missing_keys_and_uses_last_value_for_duplicate_patch_keys() {
        let files = TestFiles::new("other=keep", "new=first\nnew=last\n");

        assert_eq!(apply_patch(&files.config, &files.patch).unwrap(), 1);
        assert_eq!(files.result(), "other=keep\nnew=last\n");
    }

    #[test]
    fn retains_special_value_characters_and_ignores_invalid_patch_lines() {
        let files = TestFiles::new("key=old\n", "invalid\nkey=a&b|c\\d\n=empty\n");

        assert_eq!(apply_patch(&files.config, &files.patch).unwrap(), 1);
        assert_eq!(files.result(), "key=a&b|c\\d\n");
    }
}
