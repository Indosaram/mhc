//! `mhc doctor`: the CLI face of [`maho_doctor`], which builds the read-only report of the harness
//! configuration (sources, load diagnostics, config profile) and of the session-start model
//! profile resolution. The `/doctor` slash command renders the same report in the TUI.
//! The `omo` build keeps its own `doctor` module.

pub use maho_doctor::{DoctorReport, available_models};

const USAGE: &str = "Usage: mhc doctor

Reports the configuration files that were found and loaded, configuration problems, the active
configuration profile and the model the session-start model profile resolves to.";

pub fn run_doctor(args: &[String]) -> Result<i32, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(0);
    }
    if let Some(unknown) = args.first() {
        maho_core::output_guard::maho_write_stderr(&format!(
            "mhc doctor: unknown argument \"{unknown}\"\n{USAGE}\n"
        ));
        return Ok(2);
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let env = maho_config::process_env();
    let available = available_models()?;
    let report = maho_doctor::build_report(&cwd, &env, available.as_deref());
    println!("{}", report.lines.join("\n"));
    Ok(i32::from(report.failed))
}
