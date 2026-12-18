//! Reading a plugin world's metadata files into a [`MetadataBundle`].
//!
//! The loader only parses: it never registers a `DocType`, creates a table or
//! writes a row. Missing sub-directories are not an error (an app need not
//! declare every kind of metadata), but a missing world root is: silently
//! returning an empty bundle would hide a typo in the path.

use std::path::{Path, PathBuf};

use ferris_core::Value;
use ferris_schema::DoctypeMeta;

use super::types::{
    ACTION_DOCTYPE, ACTIONS_DIR, CLIENT_SCRIPT_DOCTYPE, CLIENT_SCRIPTS_DIR, DOCTYPES_DIR,
    DoctypeFile, FIXTURES_DIR, FixtureMode, FixtureRecord, HOOKS_FILE, HooksFile, MetadataBundle,
    MetadataError, MetadataErrorKind, MetadataRecord, PRINT_FORMAT_DOCTYPE, PRINT_FORMATS_DIR,
    REPORT_DOCTYPE, REPORTS_DIR, SERVER_SCRIPT_DOCTYPE, SERVER_SCRIPTS_DIR, SYSTEM_FIELDS,
    file_label,
};

/// Read every metadata file of the world at `dir`.
///
/// `dir` is the app world itself (`plugins/<app>/`); the app identity is its
/// final path component. Files are visited in file-name order, so a bundle is
/// deterministic. Sub-directories that do not exist are skipped, and only
/// `*.json` files are read.
///
/// # Errors
///
/// Returns the first malformed file as a [`MetadataError`] carrying its path.
/// Structural problems that only matter when combining records (duplicates,
/// unknown fixture `DocType`, reserved names) are left to [`super::validate`].
pub fn load(dir: &Path) -> Result<MetadataBundle, MetadataError> {
    if !dir.is_dir() {
        return Err(MetadataError::new(
            dir,
            MetadataErrorKind::Io,
            "the app metadata directory does not exist or is not a directory",
        ));
    }
    let app = dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            MetadataError::new(
                dir,
                MetadataErrorKind::InvalidFormat,
                "cannot derive the app name: the metadata directory has no final path component",
            )
        })?
        .to_string();

    let mut bundle = MetadataBundle::new(app, dir.to_path_buf());
    bundle.doctypes = load_doctypes(&dir.join(DOCTYPES_DIR))?;
    bundle.fixtures = load_fixtures(&dir.join(FIXTURES_DIR))?;
    bundle.hooks = load_hooks(dir)?;
    bundle.reports = load_rows(&dir.join(REPORTS_DIR), REPORT_DOCTYPE)?;
    bundle.print_formats = load_rows(&dir.join(PRINT_FORMATS_DIR), PRINT_FORMAT_DOCTYPE)?;
    bundle.server_scripts = load_rows(&dir.join(SERVER_SCRIPTS_DIR), SERVER_SCRIPT_DOCTYPE)?;
    bundle.client_scripts = load_rows(&dir.join(CLIENT_SCRIPTS_DIR), CLIENT_SCRIPT_DOCTYPE)?;
    bundle.actions = load_rows(&dir.join(ACTIONS_DIR), ACTION_DOCTYPE)?;
    Ok(bundle)
}

/// The `*.json` files directly inside `dir`, sorted by file name.
///
/// A missing directory is an empty list; any other I/O failure is returned.
fn json_files(dir: &Path) -> Result<Vec<PathBuf>, MetadataError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(MetadataError::new(
                dir,
                MetadataErrorKind::Io,
                format!("cannot read the metadata directory: {error}"),
            ));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            MetadataError::new(
                dir,
                MetadataErrorKind::Io,
                format!("cannot read a directory entry: {error}"),
            )
        })?;
        let path = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let is_json = path
            .extension()
            .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("json"));
        if is_json {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Parse one JSON file.
fn read_json(path: &Path) -> Result<serde_json::Value, MetadataError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        MetadataError::new(
            path,
            MetadataErrorKind::Io,
            format!("cannot read the file: {error}"),
        )
    })?;
    serde_json::from_str(&raw).map_err(|error| {
        MetadataError::new(
            path,
            MetadataErrorKind::InvalidJson,
            format!("not valid JSON: {error}"),
        )
    })
}

/// A file may hold one record or an array of them.
fn records_of(
    value: serde_json::Value,
    path: &Path,
) -> Result<Vec<serde_json::Value>, MetadataError> {
    match value {
        serde_json::Value::Object(_) => Ok(vec![value]),
        serde_json::Value::Array(records) => Ok(records),
        _ => Err(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            "expected a JSON object or an array of objects",
        )),
    }
}

fn object_of(
    value: serde_json::Value,
    path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, MetadataError> {
    match value {
        serde_json::Value::Object(object) => Ok(object),
        _ => Err(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            "every record must be a JSON object",
        )),
    }
}

/// The required non-empty string `key` of `object`.
fn required_string(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &Path,
) -> Result<String, MetadataError> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            MetadataError::new(
                path,
                MetadataErrorKind::MissingField,
                format!("`{key}` is required and must be a non-empty string"),
            )
        })
}

fn load_doctypes(dir: &Path) -> Result<Vec<DoctypeFile>, MetadataError> {
    let mut doctypes = Vec::new();
    for path in json_files(dir)? {
        for record in records_of(read_json(&path)?, &path)? {
            let mut meta: DoctypeMeta = serde_json::from_value(record).map_err(|error| {
                MetadataError::new(
                    &path,
                    MetadataErrorKind::InvalidFormat,
                    format!("invalid DocType declaration: {error}"),
                )
            })?;
            if meta.name.trim().is_empty() {
                return Err(MetadataError::new(
                    &path,
                    MetadataErrorKind::MissingName,
                    "a DocType declaration needs a non-empty `name`",
                ));
            }
            meta.name = meta.name.trim().to_string();
            doctypes.push(DoctypeFile {
                path: path.clone(),
                meta,
            });
        }
    }
    Ok(doctypes)
}

fn load_fixtures(dir: &Path) -> Result<Vec<FixtureRecord>, MetadataError> {
    let mut fixtures = Vec::new();
    for path in json_files(dir)? {
        let value = read_json(&path)?;
        match value {
            // Flat form: an array of rows, each carrying its own `doctype`.
            // There is no file-level wrapper, so the safe default applies:
            // existing rows are never overwritten.
            serde_json::Value::Array(records) => {
                for record in records {
                    let mut object = object_of(record, &path)?;
                    let doctype = required_string(&object, "doctype", &path)?;
                    fixtures.push(fixture_record(
                        &path,
                        &doctype,
                        FixtureMode::Create,
                        &mut object,
                    )?);
                }
            }
            // Grouped form: `{ "doctype": "...", "mode": "...", "records": [...] }`.
            serde_json::Value::Object(mut object) => {
                let doctype = required_string(&object, "doctype", &path)?;
                let mode = fixture_mode(object.remove("mode"), &path)?;
                let records = object.remove("records").ok_or_else(|| {
                    MetadataError::new(
                        &path,
                        MetadataErrorKind::MissingField,
                        "a grouped fixture needs a `records` array (or use the flat array form)",
                    )
                })?;
                let serde_json::Value::Array(records) = records else {
                    return Err(MetadataError::new(
                        &path,
                        MetadataErrorKind::InvalidFormat,
                        "`records` must be an array",
                    ));
                };
                for record in records {
                    let mut object = object_of(record, &path)?;
                    fixtures.push(fixture_record(&path, &doctype, mode, &mut object)?);
                }
            }
            _ => {
                return Err(MetadataError::new(
                    &path,
                    MetadataErrorKind::InvalidFormat,
                    "a fixture file must be an array of rows or a `{ doctype, records }` object",
                ));
            }
        }
    }
    Ok(fixtures)
}

/// Read the optional file-level `mode`.
///
/// Absent means [`FixtureMode::Create`]. An unknown spelling is an error that
/// names the file, never a silent fallback to a mode that could overwrite live
/// rows.
fn fixture_mode(
    value: Option<serde_json::Value>,
    path: &Path,
) -> Result<FixtureMode, MetadataError> {
    let Some(value) = value else {
        return Ok(FixtureMode::Create);
    };
    serde_json::from_value::<FixtureMode>(value.clone()).map_err(|_| {
        MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            format!("`mode` must be \"create\" or \"upsert\", not {value}"),
        )
    })
}

/// Turn one fixture object into a record, removing the wrapper and the system
/// fields the engine owns.
fn fixture_record(
    path: &Path,
    doctype: &str,
    mode: FixtureMode,
    object: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<FixtureRecord, MetadataError> {
    let name = required_string(object, "name", path).map_err(|mut error| {
        error.kind = MetadataErrorKind::MissingName;
        error
    })?;
    // `doctype` is the fixture's own wrapper in the flat form, but it is also a
    // real field of the `Workflow` DocType (the DocType the workflow binds to).
    // Only strip it when it repeats the fixture's target DocType, so a Workflow
    // fixture keeps its binding.
    if object.get("doctype").and_then(serde_json::Value::as_str) == Some(doctype) {
        object.remove("doctype");
    }
    strip_system_fields(object);
    Ok(FixtureRecord {
        path: path.to_path_buf(),
        doctype: doctype.to_string(),
        name,
        mode,
        value: Value::from_json(serde_json::Value::Object(std::mem::take(object))),
    })
}

fn load_rows(dir: &Path, doctype: &str) -> Result<Vec<MetadataRecord>, MetadataError> {
    let mut rows = Vec::new();
    for path in json_files(dir)? {
        for record in records_of(read_json(&path)?, &path)? {
            let mut object = object_of(record, &path)?;
            let name = required_string(&object, "name", &path).map_err(|mut error| {
                error.kind = MetadataErrorKind::MissingName;
                error
            })?;
            strip_system_fields(&mut object);
            rows.push(MetadataRecord {
                path: path.clone(),
                doctype: doctype.to_string(),
                name,
                value: Value::from_json(serde_json::Value::Object(object)),
            });
        }
    }
    Ok(rows)
}

fn strip_system_fields(object: &mut serde_json::Map<String, serde_json::Value>) {
    for field in SYSTEM_FIELDS {
        object.remove(field);
    }
}

fn load_hooks(root: &Path) -> Result<Option<HooksFile>, MetadataError> {
    let path = root.join(HOOKS_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let value = read_json(&path)?;
    if !value.is_object() {
        return Err(MetadataError::new(
            &path,
            MetadataErrorKind::InvalidHook,
            format!("`{HOOKS_FILE}` must be a JSON object"),
        ));
    }
    let hooks = serde_json::from_value::<HooksFile>(value).map_err(|error| {
        MetadataError::new(
            &path,
            MetadataErrorKind::InvalidHook,
            format!(
                "{} is not a valid hook declaration: {error}",
                file_label(&path)
            ),
        )
    })?;
    Ok(Some(hooks))
}
