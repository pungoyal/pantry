//! JSON files, written atomically (`fsync` + `0o600` + `rename` + `fsync(dir)`), serialized per process.

use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use serde::Serialize;
use serde_json::{Map, Value};
use tempfile::Builder;

static LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads a JSON object from `path`, returning an empty map only if the file does not exist.
/// Malformed JSON or a non-object root returns `InvalidData` rather than silently resetting data.
pub fn try_read_map(path: &Path) -> io::Result<Map<String, Value>> {
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected JSON object in {}", path.display()),
            )),
            Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e),
    }
}

/// Reads a JSON object from `path`, returning an empty map if missing and panicking on corrupt JSON.
pub fn read_map(path: &Path) -> Map<String, Value> {
    try_read_map(path).unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()))
}

/// Reads a JSON object from `path`, merging `default` keys underneath existing content.
pub fn read_map_or(path: &Path, mut default: Map<String, Value>) -> Map<String, Value> {
    for (k, v) in read_map(path) {
        default.insert(k, v);
    }
    default
}

fn write_unlocked<T: Serialize + ?Sized>(path: &Path, data: &T) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("data");
    let prefix = format!(".{file_name}.");
    let mut tmp = Builder::new().prefix(&prefix).tempfile_in(parent)?;

    // Pretty-printed with 1-space indent matching Python's `json.dump(..., indent=1, ensure_ascii=False)`.
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    data.serialize(&mut ser)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    tmp.write_all(&buf)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;

    let dir = File::open(parent)?;
    dir.sync_all()?;
    Ok(())
}

/// Atomically writes `data` as JSON to `path` with mode `0o600` and fsyncs both file and directory.
pub fn write<T: Serialize + ?Sized>(path: &Path, data: &T) -> io::Result<()> {
    let _guard = lock();
    write_unlocked(path, data)
}

/// Serialized read-modify-write on a JSON object file, merging `default` keys underneath existing content.
/// Edits never interleave across threads.
pub fn edit_map<R>(
    path: &Path,
    default: Map<String, Value>,
    f: impl FnOnce(&mut Map<String, Value>) -> R,
) -> io::Result<R> {
    let _guard = lock();
    let mut merged = default;
    for (k, v) in try_read_map(path)? {
        merged.insert(k, v);
    }
    let result = f(&mut merged);
    write_unlocked(path, &Value::Object(merged))?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use serde_json::json;

    use super::*;

    #[test]
    fn write_sets_0600_and_preserves_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("data.json");
        write(&path, &json!({"item": "दूध", "price": "₹30"})).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("दूध") && raw.contains("₹30"));
        let got = read_map(&path);
        assert_eq!(got["item"], "दूध");
    }

    #[test]
    fn missing_file_returns_empty_map() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_map(&dir.path().join("nope.json")).is_empty());
    }

    #[test]
    fn corrupt_json_fails_and_is_never_silently_wiped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        fs::write(&path, "{not valid json").unwrap();

        let err = try_read_map(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let err = edit_map(&path, Map::new(), |m| {
            m.insert("offer".to_string(), json!([1, 2]));
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not valid json");
    }

    #[test]
    fn concurrent_edits_never_interleave() {
        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("ledger.json"));
        let mut handles = Vec::new();
        for n in 0..20 {
            let p = path.clone();
            handles.push(thread::spawn(move || {
                let mut def = Map::new();
                def.insert("orders".to_string(), json!([]));
                edit_map(&p, def, |m| {
                    m.insert("offer".to_string(), json!([1, n]));
                })
                .unwrap();
            }));
        }
        for i in 0..20 {
            let p = path.clone();
            handles.push(thread::spawn(move || {
                let mut def = Map::new();
                def.insert("orders".to_string(), json!([]));
                edit_map(&p, def, |m| {
                    m["orders"].as_array_mut().unwrap().push(json!(i));
                })
                .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let data = read_map(&path);
        assert_eq!(data["orders"].as_array().unwrap().len(), 20);
    }
}
