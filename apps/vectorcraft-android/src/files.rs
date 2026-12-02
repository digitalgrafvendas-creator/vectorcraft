//! Android Storage Access Framework (SAF) file service implementing [`craft::host::Files`].
//!
//! Files picked via SAF are mirrored into the app's cache directory so VectorCraft's synchronous
//! engine readers/writers work on ordinary filesystem paths; writes to mirrored paths automatically
//! sync back to their `content://` URI.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use craft::host::{FileError, Files, PendingPick, PickId, PickKind, PickRequest, Picked, WriteIntent};

/// Callback bridge into Java SAF activities and `ContentResolver`.
pub trait SafBridge: Send + Sync {
    fn launch_open(&self, ticket: u64, multiple: bool, mime_types: &[String]);
    fn launch_save(&self, ticket: u64, file_name: &str, mime_type: &str);
    fn write_uri(&self, uri: &str, bytes: &[u8]) -> Result<(), String>;
}

/// No-op SAF bridge for headless unit tests.
#[derive(Default)]
pub struct NoopSafBridge;

impl SafBridge for NoopSafBridge {
    fn launch_open(&self, _ticket: u64, _multiple: bool, _mime_types: &[String]) {}
    fn launch_save(&self, _ticket: u64, _file_name: &str, _mime_type: &str) {}
    fn write_uri(&self, _uri: &str, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

struct PendingSave {
    request: PickRequest,
    bytes: Option<Vec<u8>>,
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    pending_order: VecDeque<(PickId, PickRequest)>,
    pending_saves: HashMap<u64, PendingSave>,
    answered: Vec<(PickId, Picked)>,
    uri_by_local_path: HashMap<PathBuf, String>,
    detached_saves: HashMap<u64, Vec<u8>>,
}

/// Android `Files` service backed by local app storage + SAF `content://` mirroring.
pub struct AndroidFiles {
    bridge: Arc<dyn SafBridge>,
    wake: Arc<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
}

impl AndroidFiles {
    pub fn new(bridge: Arc<dyn SafBridge>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { bridge, wake, state: Mutex::new(State::default()) }
    }

    /// Trigger a detached SAF `ACTION_CREATE_DOCUMENT` export/save (used by `Services::download`).
    pub fn save_detached(&self, file_name: &str, bytes: Vec<u8>) -> Result<(), String> {
        let name = Path::new(file_name).file_name().and_then(|n| n.to_str()).unwrap_or("vectorcraft.vectorcraft");
        let mime = guess_mime(name);
        let ticket = {
            let mut st = self.lock_state();
            st.next_ticket += 1;
            let id = st.next_ticket;
            st.detached_saves.insert(id, bytes);
            id
        };
        self.bridge.launch_save(ticket, name, mime);
        Ok(())
    }

    /// Record opened SAF files (mirrored to `pairs` of `(local_path, content_uri)`).
    pub fn on_saf_opened(&self, ticket: u64, pairs: Vec<(PathBuf, String)>) {
        {
            let mut st = self.lock_state();
            st.pending_order.retain(|(id, _)| id.0 != ticket);
            let mut paths = Vec::with_capacity(pairs.len());
            for (local, uri) in pairs {
                if !uri.is_empty() {
                    st.uri_by_local_path.insert(local.clone(), uri);
                }
                paths.push(local);
            }
            let picked = if paths.is_empty() { Picked::Cancelled } else { Picked::Paths(paths) };
            st.answered.push((PickId(ticket), picked));
        }
        (self.wake)();
    }

    /// Record a completed SAF save destination `(local_path, content_uri)`.
    pub fn on_saf_saved(&self, ticket: u64, local_path: PathBuf, content_uri: String) {
        let detached = {
            let mut st = self.lock_state();
            st.detached_saves.remove(&ticket)
        };
        if let Some(bytes) = detached {
            let _ = write_atomic(&local_path, &bytes);
            if !content_uri.is_empty() {
                let _ = self.bridge.write_uri(&content_uri, &bytes);
            }
            (self.wake)();
            return;
        }

        let pending_bytes = {
            let mut st = self.lock_state();
            st.pending_order.retain(|(id, _)| id.0 != ticket);
            if !content_uri.is_empty() {
                st.uri_by_local_path.insert(local_path.clone(), content_uri.clone());
            }
            st.pending_saves.remove(&ticket).and_then(|s| s.bytes)
        };

        let picked = match pending_bytes {
            Some(bytes) => match self.write(&local_path, &bytes, WriteIntent::Document) {
                Ok(_) => Picked::Saved { path: local_path, file_type: Some(0) },
                Err(e) => Picked::Failed(e.to_string()),
            },
            None => Picked::Saved { path: local_path, file_type: Some(0) },
        };

        self.lock_state().answered.push((PickId(ticket), picked));
        (self.wake)();
    }

    /// Record cancellation or failure of a SAF picker request.
    pub fn on_saf_cancelled(&self, ticket: u64) {
        {
            let mut st = self.lock_state();
            st.detached_saves.remove(&ticket);
            st.pending_saves.remove(&ticket);
            st.pending_order.retain(|(id, _)| id.0 != ticket);
            st.answered.push((PickId(ticket), Picked::Cancelled));
        }
        (self.wake)();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Files for AndroidFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        let ticket = {
            let mut st = self.lock_state();
            st.next_ticket += 1;
            let id = PickId(st.next_ticket);
            if request.kind == PickKind::Folder {
                st.answered.push((id, Picked::Unavailable("folder picking uses Android document picker".into())));
                return id;
            }
            st.pending_order.push_back((id, request.clone()));
            if request.kind == PickKind::Save {
                st.pending_saves.insert(id.0, PendingSave { request: request.clone(), bytes: None });
            }
            id
        };

        match request.kind {
            PickKind::Open => self.bridge.launch_open(ticket.0, false, &collect_mimes(&request)),
            PickKind::OpenMany => self.bridge.launch_open(ticket.0, true, &collect_mimes(&request)),
            PickKind::Save => {
                let name = request.file_name.as_deref().unwrap_or("Untitled.vectorcraft");
                let mime = guess_mime(name);
                self.bridge.launch_save(ticket.0, name, mime);
            }
            PickKind::Folder => {}
        }
        ticket
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        let mut st = self.lock_state();
        let pos = st.answered.iter().position(|(tid, _)| *tid == id)?;
        Some(st.answered.remove(pos).1)
    }

    fn forget(&self, id: PickId) {
        let mut st = self.lock_state();
        st.answered.retain(|(tid, _)| *tid != id);
        st.pending_order.retain(|(tid, _)| *tid != id);
        st.pending_saves.remove(&id.0);
    }

    fn pending_pick(&self) -> Option<PendingPick> {
        let st = self.lock_state();
        st.pending_order.front().map(|(_, request)| PendingPick { request: request.clone(), sheet: false })
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        std::fs::read(path).map_err(|e| with_path(e, path))
    }

    fn write(&self, path: &Path, bytes: &[u8], _intent: WriteIntent) -> Result<bool, FileError> {
        write_atomic(path, bytes)?;
        let uri = self.lock_state().uri_by_local_path.get(path).cloned();
        if let Some(uri) = uri {
            self.bridge.write_uri(&uri, bytes).map_err(FileError::Other)?;
        }
        Ok(false)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn last_folder(&self, _purpose: &str) -> Option<PathBuf> {
        None
    }

    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        let ticket = {
            let mut st = self.lock_state();
            st.next_ticket += 1;
            let id = PickId(st.next_ticket);
            st.pending_order.push_back((id, request.clone()));
            st.pending_saves.insert(id.0, PendingSave { request: request.clone(), bytes: Some(bytes) });
            id
        };
        let name = request.file_name.as_deref().unwrap_or("Untitled.vectorcraft");
        let mime = guess_mime(name);
        self.bridge.launch_save(ticket.0, name, mime);
        ticket
    }

    fn can_pick(&self) -> bool {
        true
    }

    fn browser_saves(&self) -> bool {
        false
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| with_path(e, path))?;
    }
    let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
    std::fs::write(&tmp, bytes).map_err(|e| with_path(e, path))?;
    std::fs::rename(&tmp, path).map_err(|e| with_path(e, path))?;
    Ok(())
}

fn with_path(e: std::io::Error, path: &Path) -> FileError {
    match FileError::from(e) {
        FileError::NotFound(_) => FileError::NotFound(path.to_owned()),
        FileError::PermissionDenied(_) => FileError::PermissionDenied(path.to_owned()),
        other => other,
    }
}

fn collect_mimes(request: &PickRequest) -> Vec<String> {
    let mut out = Vec::new();
    for f in &request.filters {
        for ext in &f.extensions {
            let m = ext_to_mime(ext);
            if !out.iter().any(|existing| existing == m) {
                out.push(m.to_string());
            }
        }
    }
    if out.is_empty() {
        out.push("*/*".to_string());
    }
    out
}

fn guess_mime(name: &str) -> &'static str {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("");
    ext_to_mime(ext)
}

fn ext_to_mime(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "svg" | "svgz" => "image/svg+xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "eps" | "ai" => "application/postscript",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saf_open_and_write_roundtrip_updates_uri_bridge() {
        #[derive(Default)]
        struct MockBridge {
            launched: Mutex<Vec<(u64, bool)>>,
            written: Mutex<Vec<(String, Vec<u8>)>>,
        }
        impl SafBridge for MockBridge {
            fn launch_open(&self, ticket: u64, multiple: bool, _mime_types: &[String]) {
                self.launched.lock().unwrap().push((ticket, multiple));
            }
            fn launch_save(&self, _ticket: u64, _file_name: &str, _mime_type: &str) {}
            fn write_uri(&self, uri: &str, bytes: &[u8]) -> Result<(), String> {
                self.written.lock().unwrap().push((uri.to_string(), bytes.to_vec()));
                Ok(())
            }
        }

        let bridge = Arc::new(MockBridge::default());
        let woken = Arc::new(Mutex::new(0usize));
        let wake_c = Arc::clone(&woken);
        let files = AndroidFiles::new(bridge.clone(), Arc::new(move || *wake_c.lock().unwrap() += 1));

        let ticket = files.pick(PickRequest::open("document"));
        assert_eq!(*bridge.launched.lock().unwrap(), vec![(ticket.0, false)]);

        let dir = std::env::temp_dir().join(format!("vc-android-saf-{}", std::process::id()));
        let local = dir.join("sample.svg");
        files.on_saf_opened(ticket.0, vec![(local.clone(), "content://doc/42".to_string())]);
        assert_eq!(*woken.lock().unwrap(), 1);
        assert_eq!(files.take_answer(ticket), Some(Picked::Paths(vec![local.clone()])));

        files.write(&local, b"<svg/>", WriteIntent::Document).unwrap();
        assert_eq!(&*bridge.written.lock().unwrap(), &vec![("content://doc/42".to_string(), b"<svg/>".to_vec())]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
