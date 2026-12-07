use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use serde_json::{json, Map, Value};

const LIMIT: usize = 1024 * 1024;

fn regular_owned(file: &File, what: &str) -> Result<(), String> {
    let meta = file.metadata().map_err(|_| format!("cannot inspect {what} file"))?;
    if !meta.is_file() {
        return Err(format!("{what} files must be regular files"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(format!("{what} files must be owned by this user"));
        }
    }
    Ok(())
}
fn open(path: &Path, lock: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(lock).create(lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    o.open(path)
}
pub(crate) async fn acquire_lock(dir: &Path, name: &str, secs: u64, what: &str) -> Result<File, String> {
    crate::sessions::create_dir_private(dir).map_err(|_| format!("cannot create {what} directory"))?;
    let file = open(&dir.join(name), true).map_err(|_| format!("cannot open {what} lock"))?;
    regular_owned(&file, what)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            _ => return Err(format!("{what} is busy; retry after the other operation finishes")),
        }
    }
}
pub(crate) fn save_private(dir: &Path, name: &str, bytes: &[u8], err: &str) -> Result<(), String> {
    crate::sessions::replace_atomic(&dir.join(name), bytes, 0o600, |_| Ok(())).map_err(|_| err.to_string())?;
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
fn providers_map(doc: &mut Value) -> Result<&mut Map<String, Value>, String> {
    doc.as_object_mut()
        .ok_or("providers.json must contain an object")?
        .entry("providers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| "providers.json lacks a providers object".into())
}
fn check_bytes<'a>(bytes: &'a [u8], invalid: &str) -> Result<&'a str, String> {
    if bytes.len() > LIMIT {
        return Err("provider catalog exceeds its size limit".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid)?;
    super::parse_providers_file(text).map_err(|_| invalid)?;
    Ok(text)
}
fn read_document(dir: &Path) -> Result<Value, String> {
    const INVALID: &str = "providers.json is invalid; catalog was not written";
    let mut doc = match open(&super::providers_path(dir), false) {
        Ok(file) => {
            regular_owned(&file, "provider catalog").map_err(|e| format!("cannot read providers.json: {e}"))?;
            let mut bytes = Vec::new();
            file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|_| "cannot read providers.json")?;
            serde_json::from_str::<Value>(check_bytes(&bytes, INVALID)?).map_err(|_| INVALID)?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"providers":{}}),
        Err(_) => return Err("cannot read providers.json".into()),
    };
    providers_map(&mut doc)?;
    Ok(doc)
}
/// Read raw provider entries without creating files or acquiring a write lock.
pub fn read_catalog(dir: &Path) -> Result<Map<String, Value>, String> {
    Ok(std::mem::take(providers_map(&mut read_document(dir)?)?))
}
/// Edit one provider catalog under a shared process lock, preserving unrelated JSON.
pub async fn edit_catalog<T>(
    dir: &Path,
    edit: impl FnOnce(&mut Map<String, Value>) -> Result<T, String>,
) -> Result<T, String> {
    let _lock = acquire_lock(dir, "providers.lock", 5, "provider catalog").await?;
    let mut doc = read_document(dir)?;
    let result = edit(providers_map(&mut doc)?)?;
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|_| "cannot encode provider catalog")?;
    check_bytes(&bytes, "provider catalog is invalid; catalog was not written")?;
    save_private(dir, "providers.json", &bytes, "cannot save provider catalog")?;
    super::invalidate_providers_cache();
    Ok(result)
}
