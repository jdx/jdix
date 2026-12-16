//! Replay a local compatibility case against a pre-staged root.
#[cfg(target_os = "linux")]
fn main() -> Result<std::process::ExitCode, Box<dyn std::error::Error>> {
    use std::fs::File;
    use std::io::{self, Write};
    use std::process::ExitCode;

    let [root, artifact, version, case]: [String; 4] = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: probe ROOT ARTIFACT RELOCATION_VERSION CASE.json")?;
    let case = serde_json::from_reader(File::open(case)?)?;
    let report = mise_pkg_compat::run(root.as_ref(), File::open(artifact)?, &version, case)?;
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &report)?;
    writeln!(stdout)?;
    Ok(if report.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("compatibility probes require Linux");
    std::process::ExitCode::FAILURE
}
