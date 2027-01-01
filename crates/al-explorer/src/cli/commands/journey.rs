use super::{collect_al_files, json_text, report_error, terminal_lines, terminal_text};
use crate::cli::JourneyExport;
use crate::journey_export::{self, Format};
use al_analysis::queries::references::journey::field_journey_in_scope;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub fn run(
    file: &Path,
    line: u32,
    col: u32,
    mut sources: Vec<PathBuf>,
    source_dirs: &[PathBuf],
    json: bool,
    export: JourneyExport,
) -> ExitCode {
    let format = if export.markdown {
        Some(Format::Markdown)
    } else if export.svg {
        Some(Format::Svg)
    } else if export.html {
        Some(Format::Html)
    } else {
        None
    };
    if format.is_some() && json {
        return report_error(
            "Choose one field-journey format. JSON options conflict with document exports.",
            true,
        );
    }
    // field_journey keeps the first spelling of each path for export links.
    for dir in source_dirs {
        match collect_al_files(dir) {
            Ok(files) => sources.extend(files),
            Err(error) => return report_error(&error, json),
        }
    }
    let result = match field_journey_in_scope(
        file,
        line,
        col,
        &sources,
        export.callers,
        export.include_package.as_deref(),
    ) {
        Ok(result) => result,
        Err(error) => return report_error(&error, json),
    };
    if let Some(format) = format {
        let document = match journey_export::render(&result, format, export.output.as_deref()) {
            Ok(document) => document,
            Err(error) => return report_error(error, false),
        };
        if let Some(path) = document.destination {
            if let Err(error) = save_report(&path, &document.text) {
                return report_error(
                    &format!("Cannot save --output {}: {error}", path.display()),
                    false,
                );
            }
        } else {
            println!("{}", terminal_lines(&document.text));
        }
    } else if json {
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
        if let Some(package) = &result.package {
            println!(
                "{}",
                terminal_text(&format!(
                    "Embedded source: {} / {} {}",
                    package.publisher, package.name, package.version
                ))
            );
        }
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
        for edge in result.callers.iter().flatten() {
            let w = &edge.writer;
            let location = format!("{}:{}:{}", w.file.display(), w.line, w.column);
            let row = format!(
                "{}  {}:{}:{}",
                journey_export::caller_label(edge, &location),
                edge.file.display(),
                edge.line,
                edge.column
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

// File::create_new would expose a partial report if writing failed.
fn save_report(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    writeln!(file, "{}", terminal_lines(text))?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::save_report;

    #[test]
    fn saved_report_escapes_controls_and_keeps_line_breaks_and_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        save_report(&path, "one\tcell\r\ntwo\x1b[31m").unwrap();
        assert!(save_report(&path, "replacement").is_err());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "one\tcell\r\ntwo\\u{1b}[31m\n"
        );
    }
}
