//! Render the query's evidence without following calls or attributing dynamic targets.
use al_analysis::queries::references::journey::Journey;
use al_project::trust::escape_controls;
use ratatui::text::Span;
use std::fmt::Write;
use std::path::Path;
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

fn row(
    base: &Url,
    canonical: Option<&Url>,
    file: &Path,
    line: u32,
    column: u32,
    label: String,
) -> Result<Row, &'static str> {
    let target = Url::from_file_path(file).map_err(|_| "Invalid source path")?;
    // A file URL handles platform prefixes and literal percent signs. Its
    // relative form still allows Markdown delimiters and scheme-like names.
    let relative = base
        .make_relative(&target)
        .ok_or("Sources must share a local volume")?;
    // make_relative compares URL segments literally, including Windows short
    // names and case. Only shorten a link if a viewer following it from the
    // entered URL (resolving ".." before symlinks) reaches the indexed file.
    let shorter = canonical
        .and_then(|dir| dir.make_relative(&target))
        .filter(|path| path.len() < relative.len());
    let (relative, mut href) = shorter
        .into_iter()
        .chain([relative])
        .find_map(|path| {
            let href = encoded_href(&path);
            let resolved = base.join(&href).ok()?.to_file_path().ok()?;
            if resolved != file {
                // Round-trip the canonical path through Url like the indexer
                // to handle Windows verbatim drive and UNC prefixes.
                let actual = Url::from_file_path(resolved.canonicalize().ok()?).ok()?;
                if actual != target {
                    return None;
                }
            }
            Some((path, href))
        })
        .ok_or("Cannot link this source relative to the declaration")?;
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

pub(crate) fn render(
    journey: &Journey,
    format: Format,
    input: &Path,
) -> Result<String, &'static str> {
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
    let canonical = base
        .to_file_path()
        .ok()
        .and_then(|path| path.canonicalize().ok())
        .and_then(|path| Url::from_directory_path(path).ok())
        .filter(|dir| dir != &base);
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
            &base,
            canonical.as_ref(),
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
    for lookup in &journey.dynamic_lookups {
        rows.push(row(
            &base,
            canonical.as_ref(),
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
            if i == bound {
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
        bound,
        format == Format::Html,
    );
    if format == Format::Html {
        out.push_str("<h2>Field references</h2>\n");
        for (i, r) in rows.iter().enumerate() {
            if i == bound {
                out.push_str("<h2>Unattributed dynamic lookups</h2>\n");
            }
            writeln!(out, r##"<details id="site-{i}"><summary>{}</summary><a href="{}">{}</a> · <a href="#map">Back to map</a></details>"##,
                escape(&r.label, false), r.href, escape(&r.location, false)).unwrap();
        }
        out.push_str("</html>");
    }
    Ok(out)
}

fn diagram(out: &mut String, title: &str, limits: &str, rows: &[Row], bound: usize, html: bool) {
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
<path d="M24 42 V{}" stroke="#548298"/>"##, 74 + (bound - 1) * 62).unwrap();
    for (i, r) in rows.iter().enumerate() {
        let y = 74 + i * 62;
        let color = if i < bound {
            writeln!(out, r##"<path d="M24 {y} h22" stroke="#548298"/>"##).unwrap();
            "#075985"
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
