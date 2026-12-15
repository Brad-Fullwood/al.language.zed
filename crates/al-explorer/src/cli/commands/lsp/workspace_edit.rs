//! Writes the edit of a rename to disk: every file of it or none.
//!
//! The daemon computes the edit, and this process reads and writes the files,
//! so a file can change between the two. The daemon sends the digest of the
//! text it used for each file, and a file with another text is not edited.

use std::path::{Path, PathBuf};

use al_bc::output_set::{OutputTarget, check_targets};
use al_protocol::source_digest;
use al_syntax::lone_cr_to_lf;
use serde_json::Value;

type Changes = serde_json::Map<String, Value>;

/// A file of the edit with the text it was read with and the text it gets.
struct FileEdit {
    path: PathBuf,
    original: String,
    edited: String,
}

/// The file access of the writer, so that a test can change a file or fail a
/// call between two steps.
trait Files {
    fn read(&mut self, path: &Path) -> Result<String, String>;
    fn replace(&mut self, path: &Path, text: &str) -> Result<(), String>;
}

struct Disk;

impl Files for Disk {
    fn read(&mut self, path: &Path) -> Result<String, String> {
        // Replacing a link would leave a plain file in its place, and writing
        // through it would edit a file the edit does not name.
        check_targets(&[OutputTarget {
            param: "rename",
            path: path.to_path_buf(),
        }])
        .map_err(|error| format!("{}: {error}", path.display()))?;
        std::fs::read_to_string(path)
            .map_err(|error| format!("Cannot read {}: {error}", path.display()))
    }

    /// Through a temp file in the same folder, so that a crash cannot leave
    /// half a file.
    fn replace(&mut self, path: &Path, text: &str) -> Result<(), String> {
        use std::io::Write;

        let directory = path.parent().unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(directory)
            .map_err(|error| format!("Cannot stage {}: {error}", path.display()))?;
        temp.write_all(text.as_bytes())
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|error| format!("Cannot write {}: {error}", path.display()))?;
        // `NamedTempFile` is 0600. A source file keeps the mode it had.
        if let Ok(metadata) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(temp.path(), metadata.permissions());
        }
        temp.persist(path)
            .map_err(|error| format!("Cannot replace {}: {error}", path.display()))?;
        Ok(())
    }
}

/// Applies the `changes` map of a rename, `file://` URIs with their LSP text
/// edits, and returns the number of files written. `digests` has the
/// `source_digest` of the text each URI had when the edit was computed. On an error every file has
/// the text it had before, or a newer one that somebody saved meanwhile, and
/// the error names each file for which that does not hold.
pub(super) fn apply_rename(changes: &Changes, digests: &Value) -> Result<usize, String> {
    apply(changes, digests, &mut Disk)
}

fn apply(changes: &Changes, digests: &Value, files: &mut impl Files) -> Result<usize, String> {
    let edits = plan(changes, digests, files)?;
    write_all_or_nothing(&edits, files)?;
    Ok(edits.len())
}

/// Reads every file and works out its new text. Nothing is written.
fn plan(
    changes: &Changes,
    digests: &Value,
    files: &mut impl Files,
) -> Result<Vec<FileEdit>, String> {
    let mut planned = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (uri, edits) in changes {
        let edits = match edits.as_array() {
            Some(edits) if !edits.is_empty() => edits,
            _ => continue,
        };
        let path = url::Url::parse(uri)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .ok_or_else(|| format!("Cannot resolve URI to file path: {uri}"))?;
        let original = files.read(&path)?;
        // The text the daemon works on, with the same positions.
        let read = lone_cr_to_lf(original.clone());
        if digests[uri] != source_digest(&read) {
            return Err(changed_meanwhile(&path));
        }
        // Two spellings of one path would each carry a part of its edits.
        if !seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
            return Err(format!("the edit names {} twice", path.display()));
        }
        let ranges = byte_ranges(&read, edits)
            .map_err(|error| format!("Cannot edit {}: {error}", path.display()))?;
        let mut edited = original.clone();
        for (start, end, new_text) in ranges.iter().rev() {
            edited.replace_range(*start..*end, new_text);
        }
        if edited != original {
            planned.push(FileEdit {
                path,
                original,
                edited,
            });
        }
    }
    Ok(planned)
}

/// The byte range and new text of each edit, in the order of the text.
fn byte_ranges<'a>(text: &str, edits: &'a [Value]) -> Result<Vec<(usize, usize, &'a str)>, String> {
    let mut lines = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        lines.push((start, line.strip_suffix('\r').unwrap_or(line)));
        start += line.len() + 1;
    }
    let offset = |edit: &Value, end: &str| {
        let position = &edit["range"][end];
        let (Some(line), Some(character)) =
            (position["line"].as_u64(), position["character"].as_u64())
        else {
            return Err(format!("an edit has no {end} position"));
        };
        let place = format!("line {}, character {}", line + 1, character + 1);
        let (start, line) = usize::try_from(line)
            .ok()
            .and_then(|line| lines.get(line))
            .ok_or_else(|| format!("{place} is past the end of the file"))?;
        let character = usize::try_from(character)
            .map_err(|_| format!("{place} is past the end of the line"))?;
        let column = al_syntax::utf16_col_to_byte_offset(line, character);
        // The conversion clamps a column past the end of the line and one
        // inside a surrogate pair.
        if al_syntax::byte_col_to_utf16_col(line, column) as usize != character {
            return Err(format!("{place} is not a position in the line"));
        }
        Ok(start + column)
    };
    let mut ranges = edits
        .iter()
        .map(|edit| {
            let new_text = edit["newText"].as_str().ok_or("an edit has no new text")?;
            Ok((offset(edit, "start")?, offset(edit, "end")?, new_text))
        })
        .collect::<Result<Vec<_>, String>>()?;
    ranges.sort_by_key(|(start, end, _)| (*start, *end));
    if ranges.iter().any(|(start, end, _)| start >= end) {
        return Err("an edit replaces no text".to_string());
    }
    if ranges.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err("two edits overlap".to_string());
    }
    Ok(ranges)
}

fn changed_meanwhile(path: &Path) -> String {
    format!(
        "{} changed while the rename was computed, run it again",
        path.display()
    )
}

/// Writes every file, or restores the ones already written.
fn write_all_or_nothing(edits: &[FileEdit], files: &mut impl Files) -> Result<(), String> {
    for edit in edits {
        check_unchanged(edit, files)?;
    }
    for (index, edit) in edits.iter().enumerate() {
        // A file can be saved while the ones before it are written.
        let written =
            check_unchanged(edit, files).and_then(|()| files.replace(&edit.path, &edit.edited));
        if let Err(error) = written {
            return Err(roll_back(&edits[..index], files, error));
        }
    }
    Ok(())
}

fn check_unchanged(edit: &FileEdit, files: &mut impl Files) -> Result<(), String> {
    if files.read(&edit.path)? == edit.original {
        Ok(())
    } else {
        Err(changed_meanwhile(&edit.path))
    }
}

/// Gives the `written` files their original text and returns `error` with a
/// line for each file that did not get it. A file that no longer has the text
/// this edit wrote was saved by somebody since, and keeps that text.
fn roll_back(written: &[FileEdit], files: &mut impl Files, error: String) -> String {
    let mut report = error;
    for edit in written.iter().rev() {
        let path = edit.path.display();
        let problem = match files.read(&edit.path) {
            Ok(text) if text == edit.edited => files
                .replace(&edit.path, &edit.original)
                .err()
                .map(|error| format!("{path} has the new name and could not be restored: {error}")),
            Ok(text) if text == edit.original => None,
            Ok(_) => Some(format!(
                "{path} was saved after the rename wrote it, so it keeps that text with the new \
                 name"
            )),
            Err(error) => Some(format!(
                "{path} has the new name and could not be restored: {error}"
            )),
        };
        if let Some(problem) = problem {
            report.push('\n');
            report.push_str(&problem);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "old text\n";
    const NEW: &str = "new text\n";

    fn edit(start: (u32, u32), end: (u32, u32)) -> Value {
        serde_json::json!({
            "range": {
                "start": { "line": start.0, "character": start.1 },
                "end": { "line": end.0, "character": end.1 },
            },
            "newText": "new",
        })
    }

    /// The edits of one file each.
    fn changes(files: &[(&Path, Vec<Value>)]) -> Changes {
        files
            .iter()
            .map(|(path, edits)| {
                (
                    url::Url::from_file_path(path).unwrap().to_string(),
                    edits.clone().into(),
                )
            })
            .collect()
    }

    /// Renames `old` to `new` at the start of each file.
    fn rename_edit(paths: &[&Path]) -> Changes {
        let files: Vec<_> = paths
            .iter()
            .map(|path| (*path, vec![edit((0, 0), (0, 3))]))
            .collect();
        changes(&files)
    }

    /// The digests of files that all have `text`.
    fn digests(changes: &Changes, text: &str) -> Value {
        changes
            .keys()
            .map(|uri| (uri.clone(), source_digest(text).into()))
            .collect::<Changes>()
            .into()
    }

    fn apply_to(text: &str, changes: &Changes, files: &mut impl Files) -> Result<usize, String> {
        apply(changes, &digests(changes, text), files)
    }

    /// `A.al` and `B.al`. The map of changes is sorted, so `A.al` is written
    /// first.
    fn two_files() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("A.al"), dir.path().join("B.al"));
        std::fs::write(&first, OLD).unwrap();
        std::fs::write(&second, OLD).unwrap();
        (dir, first, second)
    }

    fn text(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// The disk, with a step of the test before each call. The step gets the
    /// name of the call with its number, as in `read 3`, and fails the call by
    /// returning an error.
    struct Interrupted<F> {
        step: F,
        reads: usize,
        replaces: usize,
    }

    fn interrupted<F: FnMut(&str) -> Result<(), String>>(step: F) -> Interrupted<F> {
        Interrupted {
            step,
            reads: 0,
            replaces: 0,
        }
    }

    impl<F: FnMut(&str) -> Result<(), String>> Files for Interrupted<F> {
        fn read(&mut self, path: &Path) -> Result<String, String> {
            self.reads += 1;
            (self.step)(&format!("read {}", self.reads))?;
            Disk.read(path)
        }

        fn replace(&mut self, path: &Path, text: &str) -> Result<(), String> {
            self.replaces += 1;
            (self.step)(&format!("replace {}", self.replaces))?;
            Disk.replace(path, text)
        }
    }

    // The calls of a rename over two files: reads 1 and 2 plan the edit, 3 and
    // 4 check both files, 5 is the check of A before replace 1, 6 the check of
    // B before replace 2.

    #[test]
    #[cfg(unix)]
    fn a_failed_file_write_leaves_the_whole_workspace_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let writable = dir.path().join("A.al");
        let locked_dir = dir.path().join("locked");
        std::fs::create_dir(&locked_dir).unwrap();
        let unwritable = locked_dir.join("B.al");
        std::fs::write(&writable, OLD).unwrap();
        std::fs::write(&unwritable, OLD).unwrap();
        let lock = |mode| {
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let edit = rename_edit(&[&writable, &unwritable]);

        // Locked from the start, and locked after A was written.
        for at in ["read 1", "replace 2"] {
            let result = apply_to(
                OLD,
                &edit,
                &mut interrupted(|call| {
                    if call == at {
                        lock(0o555);
                    }
                    Ok(())
                }),
            );
            let after = (text(&writable), text(&unwritable));
            lock(0o755);

            let error = result.expect_err("an unwritable directory must fail the edit");
            assert!(error.contains("B.al"), "{error}");
            assert_eq!(after, (OLD.to_string(), OLD.to_string()), "locked at {at}");
        }
    }

    #[test]
    fn a_file_moved_before_the_write_leaves_the_others_unchanged() {
        for at in ["read 3", "read 6"] {
            let (dir, first, second) = two_files();
            let moved = dir.path().join("C.al");

            let error = apply_to(
                OLD,
                &rename_edit(&[&first, &second]),
                &mut interrupted(|call| {
                    if call == at {
                        std::fs::rename(&second, &moved).unwrap();
                    }
                    Ok(())
                }),
            )
            .unwrap_err();

            assert!(error.contains("B.al"), "{error}");
            assert_eq!((text(&first), text(&moved)), (OLD.into(), OLD.into()));
        }
    }

    #[test]
    fn a_file_saved_after_it_was_read_keeps_the_save() {
        for at in ["read 3", "read 6"] {
            let (_dir, first, second) = two_files();

            let error = apply_to(
                OLD,
                &rename_edit(&[&first, &second]),
                &mut interrupted(|call| {
                    if call == at {
                        std::fs::write(&second, "old text, saved\n").unwrap();
                    }
                    Ok(())
                }),
            )
            .unwrap_err();

            assert!(error.contains("B.al changed while"), "{error}");
            assert_eq!(text(&first), OLD);
            assert_eq!(text(&second), "old text, saved\n");
        }
    }

    #[test]
    fn a_failed_read_or_write_after_the_first_file_is_rolled_back() {
        for at in ["read 6", "replace 2"] {
            let (_dir, first, second) = two_files();
            let mut first_was_written = false;

            let error = apply_to(
                OLD,
                &rename_edit(&[&first, &second]),
                &mut interrupted(|call| {
                    if call == at {
                        first_was_written = text(&first) == NEW;
                        return Err("injected".to_string());
                    }
                    Ok(())
                }),
            )
            .unwrap_err();

            assert!(first_was_written);
            assert_eq!(error, "injected");
            assert_eq!((text(&first), text(&second)), (OLD.into(), OLD.into()));
        }
    }

    #[test]
    fn a_failed_rollback_names_the_file() {
        let (_dir, first, second) = two_files();

        let error = apply_to(
            OLD,
            &rename_edit(&[&first, &second]),
            &mut interrupted(|call| match call {
                "replace 2" => Err("disk full".to_string()),
                "replace 3" => Err("still full".to_string()),
                _ => Ok(()),
            }),
        )
        .unwrap_err();

        assert_eq!(
            error,
            format!(
                "disk full\n{} has the new name and could not be restored: still full",
                first.display()
            )
        );
        assert_eq!((text(&first), text(&second)), (NEW.into(), OLD.into()));
    }

    #[test]
    fn a_rollback_keeps_a_save_made_after_the_write() {
        let (_dir, first, second) = two_files();

        let error = apply_to(
            OLD,
            &rename_edit(&[&first, &second]),
            &mut interrupted(|call| {
                if call == "replace 2" {
                    std::fs::write(&first, "new text, saved\n").unwrap();
                    return Err("disk full".to_string());
                }
                Ok(())
            }),
        )
        .unwrap_err();

        assert!(
            error.contains("A.al was saved after the rename wrote it"),
            "{error}"
        );
        assert_eq!(text(&first), "new text, saved\n");
        assert_eq!(text(&second), OLD);
    }

    #[test]
    #[cfg(unix)]
    fn a_symbolic_link_is_refused_and_nothing_is_written() {
        let (dir, first, second) = two_files();
        let link = dir.path().join("Link.al");
        std::os::unix::fs::symlink(&second, &link).unwrap();

        let error = apply_to(OLD, &rename_edit(&[&first, &link]), &mut Disk).unwrap_err();

        assert!(error.contains("Link.al"), "{error}");
        assert!(error.contains("symbolic link"), "{error}");
        assert!(link.is_symlink());
        assert_eq!((text(&first), text(&second)), (OLD.into(), OLD.into()));
    }

    #[test]
    fn a_range_that_does_not_fit_the_text_is_refused() {
        let (_dir, first, second) = two_files();
        for (edits, says) in [
            (vec![edit((7, 0), (7, 3))], "past the end of the file"),
            (vec![edit((0, 5), (0, 9))], "not a position in the line"),
            (vec![edit((0, 3), (0, 3))], "replaces no text"),
            (vec![edit((0, 3), (0, 0))], "replaces no text"),
            (
                vec![edit((0, 0), (0, 3)), edit((0, 2), (0, 5))],
                "two edits overlap",
            ),
        ] {
            let edits = changes(&[(&first, vec![edit((0, 0), (0, 3))]), (&second, edits)]);
            let error = apply_to(OLD, &edits, &mut Disk).unwrap_err();
            assert!(error.contains("B.al") && error.contains(says), "{error}");
            assert_eq!((text(&first), text(&second)), (OLD.into(), OLD.into()));
        }
    }

    #[test]
    fn a_text_the_edit_was_not_computed_from_is_refused() {
        let (_dir, first, second) = two_files();
        let edits = rename_edit(&[&first, &second]);
        let computed_from = digests(&edits, OLD);
        // The range still fits and holds another word.
        std::fs::write(&second, "the old text\n").unwrap();

        for known in [computed_from, Value::Null] {
            let error = apply_rename(&edits, &known).unwrap_err();
            assert!(error.contains("changed while the rename"), "{error}");
            assert_eq!(text(&first), OLD);
            assert_eq!(text(&second), "the old text\n");
        }
    }

    #[test]
    fn positions_count_utf16_units() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("A.al");
        let before = "\u{1F600} one two\r\nx\r\n";
        std::fs::write(&path, before).unwrap();

        let edits = changes(&[(&path, vec![edit((0, 7), (0, 10)), edit((0, 3), (0, 6))])]);
        apply_to(before, &edits, &mut Disk).unwrap();
        assert_eq!(text(&path), "\u{1F600} new new\r\nx\r\n");

        // Inside the surrogate pair.
        let edits = changes(&[(&path, vec![edit((0, 1), (0, 2))])]);
        let error = apply_to(&text(&path), &edits, &mut Disk).unwrap_err();
        assert!(error.contains("not a position in the line"), "{error}");
    }

    #[test]
    fn a_successful_edit_writes_every_file_and_keeps_its_mode() {
        let (_dir, first, second) = two_files();
        let before = std::fs::metadata(&first).unwrap().permissions();

        assert_eq!(
            apply_to(OLD, &rename_edit(&[&first, &second]), &mut Disk).unwrap(),
            2
        );

        assert_eq!((text(&first), text(&second)), (NEW.into(), NEW.into()));
        assert_eq!(std::fs::metadata(&first).unwrap().permissions(), before);
    }
}
