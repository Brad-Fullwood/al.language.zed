use super::{json_text, report_error, terminal_text};
use al_analysis::queries::references::journey::field_journey;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub fn run(file: &Path, line: u32, col: u32, sources: &[PathBuf], json: bool) -> ExitCode {
    let result = match field_journey(file, line, col, sources) {
        Ok(result) => result,
        Err(error) => return report_error(&error, json),
    };
    if json {
        match json_text(&result) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                return report_error(&format!("Cannot encode field journey: {error}"), true);
            }
        }
    } else {
        println!(
            "{}.{}",
            terminal_text(&result.table),
            terminal_text(&result.field)
        );
        for site in result.sites {
            let procedure = site.procedure.map(|p| format!(".{p}")).unwrap_or_default();
            let subscriber = if site.subscriber { " [subscriber]" } else { "" };
            let row = format!(
                "{:<12} {}{}{}  {}:{}:{}",
                site.kind,
                site.object,
                procedure,
                subscriber,
                site.file.display(),
                site.line,
                site.column
            );
            println!("{}", terminal_text(&row));
        }
        for lookup in result.dynamic_lookups {
            let row = format!(
                "unknown      RecordRef.Field (unattributed)  {}:{}:{}",
                lookup.file.display(),
                lookup.line,
                lookup.column
            );
            println!("{}", terminal_text(&row));
        }
        println!("{}", terminal_text(result.limits));
    }
    ExitCode::SUCCESS
}
