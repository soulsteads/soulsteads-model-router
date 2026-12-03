use std::process::Command;

fn run(args: &[&str], directory: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-router"))
        .args(args)
        .current_dir(directory)
        .output()
        .expect("run router CLI")
}

#[test]
fn help_and_version_work_without_a_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let help = run(&["--help"], directory.path());
    let version = run(&["--version"], directory.path());
    for result in [&help, &version] {
        assert!(result.status.success(), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
    }
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(help_text.contains("soulsteads-router CONFIG.yaml"));
    assert!(help_text.contains("--check-config CONFIG.yaml"));
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim_end(),
        concat!("soulsteads-router ", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(directory.path().read_dir().unwrap().count(), 0);
}

#[test]
fn a_positional_path_still_loads_the_configuration() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("fixture.yaml"), "not: [valid").unwrap();
    let output = run(&["fixture.yaml"], directory.path());
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("config parse:")
    );
}
