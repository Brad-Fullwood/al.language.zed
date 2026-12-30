//! Render the query's evidence without following calls or attributing dynamic targets.
use al_analysis::queries::references::journey::{Caller, Journey};
use al_project::trust::escape_controls;
use ratatui::text::Span;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Markdown,
    Svg,
    Html,
}

struct Row {
    label: String,
    location: String,
    href: String,
}

fn encoded_href(relative: &str) -> String {
    let mut href = String::from("./");
    for byte in relative.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/%".contains(&byte) {
            href.push(byte as char);
        } else {
            write!(href, "%{byte:02X}").unwrap();
        }
    }
    href
}

// Viewers remove ".." before following symlinks. Resolve each entered
// ancestor independently: the parent of a symlink target can be unrelated.
// The nearest manifest or working directory bounds a loose source tree.
fn export_ancestors(base: &Url) -> Result<Vec<Url>, &'static str> {
    let directory = base
        .to_file_path()
        .map_err(|_| "Invalid declaration path")?;
    let cwd = std::env::current_dir().map_err(|_| "Invalid working directory")?;
    let boundary = directory
        .ancestors()
        .find(|dir| *dir == cwd || dir.join("app.json").is_file())
        .unwrap_or(&directory);
    let mut ancestors = Vec::new();
    for dir in directory.ancestors() {
        let resolved = dir.canonicalize().map_err(|_| "Invalid export directory")?;
        ancestors.push(Url::from_directory_path(resolved).map_err(|_| "Invalid export path")?);
        if dir == boundary {
            break;
        }
    }
    Ok(ancestors)
}

fn row(
    base: &Url,
    ancestors: &[Url],
    file: &Path,
    line: u32,
    column: u32,
    label: String,
) -> Result<Row, &'static str> {
    let target = Url::from_file_path(file).map_err(|_| "Invalid source path")?;
    let (relative, mut href) = ancestors
        .iter()
        .enumerate()
        .find_map(|(depth, ancestor)| {
            // A directory URL ends in a slash. Only accept descendants:
            // make_relative could climb above the project and name a profile.
            let suffix = target.as_str().strip_prefix(ancestor.as_str())?;
            let path = format!("{}{suffix}", "../".repeat(depth));
            let href = encoded_href(&path);
            let resolved = base.join(&href).ok()?.to_file_path().ok()?;
            if resolved != file {
                // Round-trip through Url like the indexer for verbatim Windows paths.
                let actual = Url::from_file_path(resolved.canonicalize().ok()?).ok()?;
                if actual != target {
                    return None;
                }
            }
            Some((path, href))
        })
        .ok_or("Cannot link this source within the export project")?;
    write!(href, "#L{line}C{column}").unwrap();
    // Use the original path components for human-readable labels, including
    // parent directories when two files have the same name.
    let mut name = String::new();
    let mut components = file.iter().rev();
    for part in relative.rsplit('/') {
        let component = if part == ".." {
            "..".into()
        } else {
            components
                .next()
                .ok_or("Missing source component")?
                .to_string_lossy()
        };
        if !name.is_empty() {
            name.insert(0, '/');
        }
        name.insert_str(0, &component);
    }
    Ok(Row {
        label,
        location: format!("{name}:{line}:{column}"),
        href,
    })
}

// Rust's format strings don't escape document text. Keep data out of attributes
// except for the restricted relative links above.
fn escape(text: &str, markdown: bool) -> String {
    let mut out = String::new();
    // GFM also recognises bare URLs and email addresses outside link syntax.
    // Leave ordinary AL member separators and file:line:column labels intact.
    let autolink = markdown
        && (text.contains('@')
            || text.contains("://")
            || text.to_ascii_lowercase().contains("www."));
    for c in escape_controls(text).chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ if (markdown && r"\`*_{}[]()#+!|~".contains(c))
                || (autolink && ".@:".contains(c)) =>
            {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

// Windows canonicalisation expands short names, restores case and adds a
// verbatim prefix. Check each directory itself for junctions and other
// reparse points instead of treating those spelling changes as symlinks.
#[cfg(windows)]
fn check_report_ancestors(entered: &Path) -> Result<(), &'static str> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    for dir in entered.ancestors() {
        let metadata = dir
            .symlink_metadata()
            .map_err(|_| "Invalid --output directory")?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("Use the real directory path for --output, without symlink aliases");
        }
    }
    Ok(())
}

// Derive the boundary only from the declaration. Starting a fresh project
// search at the report could admit sources above the original boundary.
fn report_path(output: &Path, boundary: &Url) -> Result<(PathBuf, Vec<Url>), &'static str> {
    let invalid = "--output needs a new report filename";
    let name = output.file_name().ok_or(invalid)?;
    let parent = output.parent().ok_or(invalid)?;
    // Path::file_name normalises trailing separators and "/.". Check only
    // the final spelling so platform separators and interior "." still work.
    if !output
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(name.as_encoded_bytes())
        || name.eq_ignore_ascii_case("app.json")
        || output
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("al"))
    {
        return Err(
            "Choose a report filename for --output, not a directory, app.json or AL source",
        );
    }
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let directory = parent
        .canonicalize()
        .map_err(|_| "Choose an existing directory for --output")?;
    if !directory.is_dir() {
        return Err("Choose an existing directory for --output");
    }
    // A viewer normalises .. before following links. Require the entered
    // directory URL and the physical one to agree for a saved report.
    let entered = std::path::absolute(parent).map_err(|_| "Invalid --output directory")?;
    let invalid = "Invalid --output directory";
    #[cfg(windows)]
    check_report_ancestors(&entered)?;
    let url = Url::from_directory_path(entered).map_err(|_| invalid)?;
    let viewer = Url::parse(url.as_str()).map_err(|_| invalid)?;
    #[cfg(windows)]
    let viewer = {
        let path = viewer.to_file_path().map_err(|_| invalid)?;
        Url::from_directory_path(path.canonicalize().map_err(|_| invalid)?).map_err(|_| invalid)?
    };
    let physical = Url::from_directory_path(&directory).map_err(|_| invalid)?;
    if viewer != physical {
        return Err("Use the real directory path for --output, without symlink aliases");
    }
    let outside = "Choose an --output directory inside the declaration project";
    if !physical.as_str().starts_with(boundary.as_str()) {
        return Err(outside);
    }
    let mut ancestors = Vec::new();
    for dir in directory.ancestors() {
        ancestors.push(Url::from_directory_path(dir).map_err(|_| invalid)?);
        if ancestors.last() == Some(boundary) {
            return Ok((directory.join(name), ancestors));
        }
        if dir.join("app.json").is_file() {
            break;
        }
    }
    Err(outside)
}

pub(crate) struct Document {
    pub text: String,
    pub destination: Option<PathBuf>,
}

pub(crate) fn render(
    journey: &Journey,
    format: Format,
    output: Option<&Path>,
) -> Result<Document, &'static str> {
    let input = &journey.declaration_path;
    // Viewers resolve ".." against the entered URL before following symlinks.
    // Canonicalising the parent here can send links to a different directory.
    let parent = input
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = std::path::absolute(parent).map_err(|_| "Invalid declaration directory")?;
    let base = Url::from_directory_path(directory).map_err(|_| "Invalid declaration path")?;
    // from_directory_path preserves ".." on Unix. Parse as a viewer would.
    let base = Url::parse(base.as_str()).map_err(|_| "Invalid declaration path")?;
    let ancestors = export_ancestors(&base)?;
    let (base, ancestors, destination) = if let Some(output) = output {
        let (path, dirs) =
            report_path(output, ancestors.last().ok_or("Missing project directory")?)?;
        (dirs[0].clone(), dirs, Some(path))
    } else {
        (base, ancestors, None)
    };
    let text = render_rows(journey, format, &base, &ancestors)?;
    Ok(Document { text, destination })
}

pub(crate) fn caller_label(edge: &Caller, location: &str) -> String {
    let writer = &edge.writer;
    format!(
        "caller · {}.{} → {}.{} ({location})",
        edge.object, edge.procedure, writer.object, writer.procedure
    )
}

fn render_rows(
    journey: &Journey,
    format: Format,
    base: &Url,
    ancestors: &[Url],
) -> Result<String, &'static str> {
    let title = escape(
        &format!("{}.{}", journey.table, journey.field),
        format == Format::Markdown,
    );
    let mut rows = Vec::new();
    for site in &journey.sites {
        let mut label = format!("{} · {}", site.kind, site.object);
        if let Some(name) = &site.procedure {
            write!(label, ".{name}").unwrap();
        }
        if site.subscriber {
            label.push_str(" [subscriber]");
        }
        rows.push(row(
            base,
            ancestors,
            &site.file,
            site.line,
            site.column,
            label,
        )?);
    }
    if !journey.sites.iter().any(|s| s.kind == "declaration") {
        return Err("Missing field declaration");
    }
    let bound = rows.len();
    for edge in journey.callers.iter().flatten() {
        let w = &edge.writer;
        let writer = row(base, ancestors, &w.file, w.line, w.column, String::new())?;
        rows.push(row(
            base,
            ancestors,
            &edge.file,
            edge.line,
            edge.column,
            caller_label(edge, &writer.location),
        )?);
    }
    let dynamic = rows.len();
    for lookup in &journey.dynamic_lookups {
        rows.push(row(
            base,
            ancestors,
            &lookup.file,
            lookup.line,
            lookup.column,
            "unknown · RecordRef.Field (unattributed)".into(),
        )?);
    }
    let limits = escape(journey.limits, format == Format::Markdown);
    let mut out = String::new();
    if format == Format::Markdown {
        writeln!(out, "# {title}\n\n{limits}\n\n## Field references\n").unwrap();
        for (i, r) in rows.iter().enumerate() {
            if i == bound && i < dynamic {
                out.push_str("\n## Direct callers of writers\n\n");
            }
            if i == dynamic {
                out.push_str("\n## Unattributed dynamic lookups\n\n");
            }
            writeln!(
                out,
                "- {} — [{}]({})",
                escape(&r.label, true),
                escape(&r.location, true),
                r.href
            )
            .unwrap();
        }
        return Ok(out);
    }
    if format == Format::Html {
        write!(out, r#"<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>body{{max-width:72rem;margin:2rem auto;padding:0 1rem;font:1rem/1.5 system-ui;color:#17324a;overflow-wrap:anywhere}}
svg{{max-width:100%;height:auto}}summary{{cursor:pointer}}details{{padding:.6rem;border-bottom:1px solid #ccdbe5}}
details:target{{background:#fff2c7}}a{{color:#075985}}a:hover text,a:focus text{{text-decoration:underline}}</style>
<h1 id="map">{title}</h1><p>{limits}</p><p>Select a site in the diagram to find its source link below.</p>
"#).unwrap();
    }
    diagram(
        &mut out,
        &title,
        &limits,
        &rows,
        bound..dynamic,
        format == Format::Html,
    );
    if format == Format::Html {
        out.push_str("<h2>Field references</h2>\n");
        for (i, r) in rows.iter().enumerate() {
            if i == bound && i < dynamic {
                out.push_str("<h2>Direct callers of writers</h2>\n");
            }
            if i == dynamic {
                out.push_str("<h2>Unattributed dynamic lookups</h2>\n");
            }
            writeln!(out, r##"<details id="site-{i}"><summary>{}</summary><a href="{}">{}</a> · <a href="#map">Back to map</a></details>"##,
                escape(&r.label, false), r.href, escape(&r.location, false)).unwrap();
        }
        out.push_str("</html>");
    }
    Ok(out)
}

fn diagram(
    out: &mut String,
    title: &str,
    limits: &str,
    rows: &[Row],
    callers: std::ops::Range<usize>,
    html: bool,
) {
    let width = rows
        .iter()
        .flat_map(|r| [&r.label, &r.location])
        .map(|s| Span::raw(escape_controls(s)).width())
        .chain([Span::raw(title).width(), 70])
        .max()
        .unwrap()
        * 12
        + 90;
    let height = 90 + rows.len() * 62;
    writeln!(out, r##"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" font-family="monospace" font-size="15">
<title>{title}</title><desc>{limits}</desc>
<rect width="100%" height="100%" rx="12" fill="#f2f7fa"/>
<text x="18" y="30" fill="#17324a" font-weight="bold">{title}</text>
<path d="M24 42 V{}" stroke="#548298"/>"##, 74 + (callers.start - 1) * 62).unwrap();
    for (i, r) in rows.iter().enumerate() {
        let y = 74 + i * 62;
        let color = if i < callers.start {
            writeln!(out, r##"<path d="M24 {y} h22" stroke="#548298"/>"##).unwrap();
            "#075985"
        } else if callers.contains(&i) {
            "#17634e"
        } else {
            "#92400e"
        };
        let link = if html {
            format!("#site-{i}")
        } else {
            r.href.clone()
        };
        writeln!(out, r##"<a href="{link}" fill="{color}"><text x="56" y="{y}">{}</text><text x="56" y="{}" font-size="13" text-decoration="underline">{}</text></a>"##,
            escape(&r.label, false), y + 21, escape(&r.location, false)).unwrap();
    }
    out.push_str("</svg>\n");
}
