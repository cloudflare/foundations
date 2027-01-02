#![cfg(all(feature = "cli", feature = "settings-env"))]

use foundations::BootstrapResult;
use foundations::cli::Cli;
use foundations::settings::settings;

#[settings]
struct TestSettings {
    a: u32,
    b: String,
}

fn parse_args(args: &[&str]) -> BootstrapResult<Cli<TestSettings>> {
    let args = ["test"].iter().chain(args);

    Cli::new_from_os_args(&foundations::service_info!(), vec![], args)
}

#[test]
fn settings_from_env() {
    // SAFETY: this is the only test that changes or reads these variables, and it only does so
    // through the standard library.
    unsafe {
        std::env::set_var("CLI_TEST_A", "1");
        std::env::set_var("CLI_TEST_B", "foo");
    }

    for args in [&["-e", "CLI_TEST"], &["--env", "CLI_TEST"]] {
        let settings = parse_args(args).unwrap().settings;

        assert_eq!(settings.a, 1);
        assert_eq!(settings.b, "foo");
    }

    assert!(parse_args(&["-e", "CLI_TEST_UNSET"]).is_err());
}

#[test]
fn config_source_is_required_and_exclusive() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(&file, "a: 2").unwrap();
    let path = file.path().to_str().unwrap();

    assert_eq!(parse_args(&["-c", path]).unwrap().settings.a, 2);
    assert!(parse_args(&[]).is_err());

    let err = parse_args(&["-c", path, "-e", "CLI_TEST"]).err().unwrap();
    assert!(err.to_string().contains("cannot be used with"), "{err}");
}
