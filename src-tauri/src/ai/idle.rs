//! Keep model weights hot only while in use or recently returned to the cache.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use tauri::AppHandle;

use super::{
    catalog::{self, ModelSpec},
    device::{self, SessionDevice, SessionStatus},
    error, model,
    packages::{self, Stamps},
};

pub(super) const SEARCH_IDLE: Duration = Duration::from_secs(300);
pub(super) const PEOPLE_IDLE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(1);

type Status<T> = fn(&T) -> Result<Vec<SessionStatus>, String>;
type Loader<T> = fn(&Path, &'static ModelSpec, &SessionDevice) -> Result<T, String>;

pub(super) struct Loaded<T> {
    id: &'static str,
    directory: PathBuf,
    stamps: Stamps,
    runtime: Arc<T>,
    idle_since: Option<Instant>,
}

impl<T> Loaded<T> {
    pub(super) fn new(
        id: &'static str,
        directory: PathBuf,
        stamps: Stamps,
        runtime: Arc<T>,
    ) -> Self {
        Self {
            id,
            directory,
            stamps,
            idle_since: (Arc::strong_count(&runtime) == 1).then(Instant::now),
            runtime,
        }
    }

    /// Validate activation candidates before replacing either the selection or the live cache.
    pub(super) fn verified(
        app: &AppHandle,
        base: &Path,
        spec: &'static ModelSpec,
        load: Loader<T>,
    ) -> Result<Self, String> {
        model::regular_directory(base)?;
        let directory = base.join(spec.id);
        model::regular_directory(&directory)?;
        let stamps = packages::stamps(&directory, &spec.assets)?;
        model::verify_spec(&directory, spec)?;
        let runtime = load(&directory, spec, &SessionDevice::preferred(app)?)?;
        if stamps != packages::stamps(&directory, &spec.assets)? {
            return Err("模型文件在加载时发生变化，请重新尝试。".into());
        }
        Ok(Self::new(spec.id, directory, stamps, Arc::new(runtime)))
    }

    pub(super) fn reuse(
        &mut self,
        base: &Path,
        spec: &ModelSpec,
    ) -> Result<Option<Arc<T>>, String> {
        if self.id != spec.id || self.directory != base.join(spec.id) {
            return Ok(None);
        }
        model::regular_directory(base)?;
        model::regular_directory(&self.directory)?;
        if self.stamps != packages::stamps(&self.directory, &spec.assets)? {
            return Ok(None);
        }
        Ok(Some(self.checkout()))
    }

    fn checkout(&mut self) -> Arc<T> {
        // Also catches a short query which starts and finishes between two polls.
        self.idle_since = None;
        self.runtime.clone()
    }

    fn expired(&mut self, now: Instant, timeout: Duration) -> bool {
        if Arc::strong_count(&self.runtime) != 1 {
            self.idle_since = None;
            return false;
        }
        now.duration_since(*self.idle_since.get_or_insert(now)) >= timeout
    }
}

struct State<T> {
    loaded: Option<Loaded<T>>,
    // Keep admission conservative after a CPU fallback, without retaining the weights.
    cpu_model: Option<&'static str>,
}

pub(super) struct Cache<T> {
    state: Arc<Mutex<State<T>>>,
    timeout: Duration,
    sessions: Status<T>,
}

impl<T: Send + Sync + 'static> Cache<T> {
    pub(super) fn new(timeout: Duration, sessions: Status<T>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                loaded: None,
                cpu_model: None,
            })),
            timeout,
            sessions,
        }
    }

    pub(super) fn clear(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(error)?;
        state.cpu_model = None;
        let old = state.loaded.take();
        drop(state);
        drop(old);
        Ok(())
    }

    pub(super) fn status(&self, id: &str) -> Result<Vec<SessionStatus>, String> {
        let state = self.state.lock().map_err(error)?;
        match &state.loaded {
            Some(model) if model.id == id => (self.sessions)(&model.runtime),
            _ => Ok(Vec::new()),
        }
    }

    pub(super) fn allows_directml(&self, id: &str) -> Result<bool, String> {
        let state = self.state.lock().map_err(error)?;
        match &state.loaded {
            Some(model) if model.id == id => Ok((self.sessions)(&model.runtime)?
                .iter()
                .all(|session| session.directml)),
            _ => Ok(state.cpu_model != Some(id)),
        }
    }

    pub(super) fn runtime(
        &self,
        app: &AppHandle,
        base: &Path,
        spec: &'static ModelSpec,
        load: Loader<T>,
    ) -> Result<Arc<T>, String> {
        // Serialize the entire cold load so simultaneous queries and indexing share one session.
        let mut state = self.state.lock().map_err(error)?;
        if let Some(model) = &mut state.loaded
            && let Some(runtime) = model.reuse(base, spec)?
        {
            return Ok(runtime);
        }
        let mut loaded = Loaded::verified(app, base, spec, load)?;
        let runtime = loaded.checkout();
        if spec.id == catalog::active(spec.kind).id {
            let handle = app.clone();
            self.store(&mut state, loaded, move || device::notify(&handle));
            drop(state);
            device::notify(app);
        }
        Ok(runtime)
    }

    pub(super) fn publish(&self, app: &AppHandle, loaded: Loaded<T>) -> Result<(), String> {
        let mut state = self.state.lock().map_err(error)?;
        let handle = app.clone();
        self.store(&mut state, loaded, move || device::notify(&handle));
        drop(state);
        device::notify(app);
        Ok(())
    }

    fn store(
        &self,
        state: &mut State<T>,
        loaded: Loaded<T>,
        on_release: impl FnOnce() + Send + 'static,
    ) {
        let slot = self.state.clone();
        let watched = Arc::downgrade(&loaded.runtime);
        let timeout = self.timeout;
        let sessions = self.sessions;
        state.cpu_model = None;
        state.loaded = Some(loaded);
        let worker = thread::Builder::new()
            .name("photosys-model-idle".into())
            .spawn(move || {
                loop {
                    thread::sleep(POLL.min(timeout));
                    let Ok(mut state) = slot.lock() else { return };
                    let Some(model) = &mut state.loaded else {
                        return;
                    };
                    // A delayed worker must never retire a newly selected or repaired model.
                    if !watched.ptr_eq(&Arc::downgrade(&model.runtime)) {
                        return;
                    }
                    if !model.expired(Instant::now(), timeout) {
                        continue;
                    }
                    let old = state.loaded.take().unwrap();
                    if !sessions(&old.runtime).is_ok_and(|all| all.iter().all(|s| s.directml)) {
                        state.cpu_model = Some(old.id);
                    }
                    drop(state);
                    drop(old);
                    on_release();
                    return;
                }
            });
        if worker.is_err() {
            // If a timer cannot be spawned, let the caller own the session for this operation.
            state.loaded = None;
        }
    }
}

#[cfg(test)]
pub(crate) fn benchmark_release<T: Send + Sync + 'static>(
    runtime: Arc<T>,
    timeout: Duration,
) -> std::sync::mpsc::Receiver<()> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let cache = Cache::new(timeout, |_| Ok(Vec::new()));
    cache.store(
        &mut cache.state.lock().unwrap(),
        Loaded::new("benchmark", PathBuf::new(), vec![], runtime),
        move || {
            let _ = sender.send(());
        },
    );
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc};

    #[test]
    fn expiry_starts_after_last_release_and_short_queries_reset_it() {
        let parent = tempfile::tempdir().unwrap();
        let spec = catalog::default_model(super::super::ModelKind::Search);
        let path = parent.path().join(spec.id);
        fs::create_dir(&path).unwrap();
        for asset in &spec.assets {
            fs::write(path.join(asset.name), b"fixture").unwrap();
        }
        let stamps = packages::stamps(&path, &spec.assets).unwrap();
        let mut loaded = Loaded::new(spec.id, path.clone(), stamps, Arc::new(()));
        let now = Instant::now();
        let query = loaded.reuse(parent.path(), spec).unwrap().unwrap();
        assert!(!loaded.expired(now, PEOPLE_IDLE));
        assert!(!loaded.expired(now + SEARCH_IDLE, PEOPLE_IDLE));
        drop(query);
        let idle = now + SEARCH_IDLE;
        assert!(!loaded.expired(idle, PEOPLE_IDLE));
        assert!(!loaded.expired(idle + PEOPLE_IDLE - POLL, PEOPLE_IDLE));
        drop(loaded.reuse(parent.path(), spec).unwrap().unwrap());
        assert!(!loaded.expired(idle + PEOPLE_IDLE, PEOPLE_IDLE));
        assert!(loaded.expired(idle + PEOPLE_IDLE * 2, PEOPLE_IDLE));
        fs::write(path.join(spec.assets[0].name), b"changed asset").unwrap();
        assert!(loaded.reuse(parent.path(), spec).unwrap().is_none());
    }

    #[test]
    fn stale_worker_cannot_evict_replacement_and_cpu_fallback_survives_idle() {
        let cache = Cache::new(Duration::from_millis(10), |directml: &bool| {
            Ok(vec![SessionStatus {
                directml: *directml,
                fallback: None,
            }])
        });
        let (tx, rx) = mpsc::channel();
        let replacement = Arc::new(false);
        let weak = Arc::downgrade(&replacement);
        {
            let mut state = cache.state.lock().unwrap();
            let stale = tx.clone();
            cache.store(
                &mut state,
                Loaded::new("old", PathBuf::new(), vec![], Arc::new(true)),
                move || {
                    stale.send("stale").unwrap();
                },
            );
            cache.store(
                &mut state,
                Loaded::new("new", PathBuf::new(), vec![], replacement.clone()),
                move || {
                    tx.send("released").unwrap();
                },
            );
        }
        assert_eq!(cache.status("new").unwrap().len(), 1);
        assert!(!cache.allows_directml("new").unwrap());
        drop(replacement);
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "released");
        assert!(weak.upgrade().is_none());
        assert!(cache.status("new").unwrap().is_empty());
        assert!(!cache.allows_directml("new").unwrap());
        assert!(cache.allows_directml("other").unwrap());
        cache.clear().unwrap();
        assert!(cache.allows_directml("new").unwrap());
    }
}
