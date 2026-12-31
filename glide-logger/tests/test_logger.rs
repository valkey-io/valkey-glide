/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */
use test_env_helpers::*;

#[cfg(test)]
#[after_all]
#[before_all]
mod tests {
    use glide_logger::{init, log_debug, log_trace, log_with_fields};
    use rand::{RngExt, distr::Alphanumeric};
    use serde_json::Value;
    use std::{
        fs::{read_dir, read_to_string, remove_dir_all},
        path::Path,
    };
    const FILE_DIRECTORY: &str = "glide-logs";

    fn generate_random_string(length: usize) -> String {
        rand::rng()
            .sample_iter(&Alphanumeric)
            .take(length)
            .map(char::from)
            .collect()
    }

    fn get_file_contents(file_name: &str) -> String {
        let files = read_dir(FILE_DIRECTORY).unwrap();
        let file = files
            .into_iter()
            .find(|path| {
                path.as_ref()
                    .unwrap()
                    .path()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(file_name)
            })
            .unwrap();
        read_to_string(file.unwrap().path()).unwrap()
    }

    #[test]
    fn init_does_not_create_log_directory_when_console_init() {
        init(Some(glide_logger::Level::Trace), None);
        let dir_exists = Path::new(FILE_DIRECTORY).is_dir();
        assert!(!dir_exists);
    }

    #[test]
    fn log_to_console_works_after_multiple_inits_diff_log_level() {
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Trace), None);
        init(Some(glide_logger::Level::Debug), None);
        // you should see in the console something like '2023-07-07T06:57:54.446236Z DEBUG glide_logger: e49NaJ5J41 - foo'
        log_debug(identifier.clone(), "foo");
        // make sure that something like '2023-07-07T06:57:54.446236Z DEBUG glide_logger: e49NaJ5J41 - boo' does not appear
        log_trace(identifier, "boo");
    }

    #[test]
    fn log_to_console_does_not_create_log_directory_when_console_init() {
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Trace), None);
        // you should see in the console something like '2023-07-07T06:57:54.446236Z TRACE glide_logger: e49NaJ5J41 - foo'
        log_trace(identifier.clone(), "foo");
        let dir_exists = Path::new(FILE_DIRECTORY).is_dir();
        assert!(!dir_exists);
    }

    #[test]
    fn log_to_file_works_after_multiple_inits() {
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Trace), Some(identifier.as_str()));
        init(Some(glide_logger::Level::Debug), Some(identifier.as_str()));
        log_debug(identifier.clone(), "foo");
        let contents = get_file_contents(identifier.as_str());
        assert!(
            contents.contains(identifier.as_str()),
            "Contents: {contents}"
        );
        assert!(contents.contains("foo"), "Contents: {contents}");
    }

    #[test]
    fn log_with_fields_writes_typed_json_fields() {
        let identifier = generate_random_string(10);
        // SAFETY: the suite runs on one thread (`--test-threads=1`), and only `init` reads the variable.
        unsafe { std::env::set_var("GLIDE_LOG_FORMAT", "json") };
        init(Some(glide_logger::Level::Debug), Some(identifier.as_str()));
        unsafe { std::env::remove_var("GLIDE_LOG_FORMAT") };

        log_debug(identifier.as_str(), "plain line");
        log_with_fields!(
            DEBUG,
            identifier.as_str(),
            "decode failed",
            buffer_len = 512_u64,
            recoverable = false
        );

        let contents = get_file_contents(identifier.as_str());
        // Every line is JSON, the plain one included.
        let lines: Vec<Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).expect(&contents))
            .collect();
        let line = &lines[1];
        assert!(line["timestamp"].is_string(), "Contents: {contents}");
        assert_eq!(line["level"], "DEBUG");
        assert_eq!(
            line["fields"]["message"],
            format!("{identifier} - decode failed")
        );
        assert_eq!(line["fields"]["buffer_len"], 512);
        assert_eq!(line["fields"]["recoverable"], false);
    }

    #[test]
    fn log_to_file_works_after_console_init() {
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Trace), None);
        init(Some(glide_logger::Level::Trace), Some(identifier.as_str()));
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Debug), Some(identifier.as_str()));
        log_debug(identifier.clone(), "foo");
        log_trace(identifier.clone(), "boo");
        let contents = get_file_contents(identifier.as_str());
        assert!(
            contents.contains(identifier.as_str()),
            "Contents: {contents}"
        );
        assert!(contents.contains("foo"), "Contents: {contents}");
        assert!(!contents.contains("boo"));
    }

    #[test]
    fn log_to_file_disabled_after_console_init() {
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Trace), Some(identifier.as_str()));
        log_trace(identifier.clone(), "foo");
        init(Some(glide_logger::Level::Trace), None);
        log_trace(identifier.clone(), "boo");
        let contents = get_file_contents(identifier.as_str());
        assert!(
            contents.contains(identifier.as_str()),
            "Contents: {contents}"
        );
        assert!(contents.contains("foo"), "Contents: {contents}");
        assert!(!contents.contains("boo"), "Contents: {contents}");
    }

    #[test]
    fn log_to_file_gets_log_crate_records() {
        let identifier = generate_random_string(10);
        init(Some(glide_logger::Level::Debug), Some(identifier.as_str()));
        tracing_log::log::warn!(target: "glide_logger", "{identifier} - from the log crate");
        let contents = get_file_contents(identifier.as_str());
        assert!(
            contents.contains("from the log crate"),
            "Contents: {contents}"
        );
    }

    fn clean() -> Result<(), std::io::Error> {
        remove_dir_all(FILE_DIRECTORY)
    }

    fn after_all() {
        clean().expect("Cannot remove log directory");
    }

    fn before_all() {
        let _ = clean();
    }
}
