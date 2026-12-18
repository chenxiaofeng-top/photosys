//! Independent face model selection and verified installation.
use super::{
    catalog::{self, ModelSpec},
    device::{self, SessionStatus},
    error,
    faces::FaceRuntime,
    idle::{Cache, Loaded, PEOPLE_IDLE},
    model::{
        self, InstallProgress, ModelKind, ModelStatus, PEOPLE_GENERATION, Source, regular_directory,
    },
    packages,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{AppHandle, Manager, ipc::Channel};
static TASK: Mutex<()> = Mutex::new(());
static CANCEL: AtomicBool = AtomicBool::new(false);
static LOADED: LazyLock<Cache<FaceRuntime>> =
    LazyLock::new(|| Cache::new(PEOPLE_IDLE, FaceRuntime::inference_status));

fn config(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_config_dir()
        .map_err(error)?
        .join("ai-people-model-directory"))
}
fn selected(app: &AppHandle) -> Result<Option<PathBuf>, String> {
    match fs::read_to_string(config(app)?) {
        Ok(s) => Ok(Some(PathBuf::from(s))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => super::selected_directory(app),
        Err(e) => Err(error(e)),
    }
}
pub(crate) fn runtime(app: &AppHandle) -> Result<Arc<FaceRuntime>, String> {
    let base = selected(app)?.ok_or("请先选择人物模型目录并安装模型。")?;
    LOADED.runtime(
        app,
        &base,
        catalog::active(ModelKind::People),
        FaceRuntime::load_with_device,
    )
}

pub(super) fn inference_status() -> Result<Vec<SessionStatus>, String> {
    LOADED.status(catalog::active(ModelKind::People).id)
}

pub(super) fn allows_directml() -> Result<bool, String> {
    LOADED.allows_directml(catalog::active(ModelKind::People).id)
}

pub(super) fn ensure_installed(app: &AppHandle) -> Result<(), String> {
    let _task = TASK.try_lock().map_err(|_| "请等待人物模型安装结束。")?;
    model::require_installed(selected(app)?, ModelKind::People)
}

pub(crate) fn status_for(app: &AppHandle, spec: &'static ModelSpec) -> Result<ModelStatus, String> {
    let task = TASK.try_lock();
    let busy = task.is_err().then_some("正在安装人物模型…");
    Ok(model::model_status(selected(app)?, spec, busy))
}

pub(crate) fn set_directory(app: &AppHandle, directory: &str) -> Result<ModelStatus, String> {
    let task = TASK.try_lock().map_err(|_| "请先取消人物模型安装。")?;
    let _index = crate::library::people::stop_and_wait()?;
    let path = Path::new(directory);
    if !path.is_absolute() {
        return Err("请选择完整的模型目录路径。".into());
    }
    regular_directory(path)?;
    let config = config(app)?;
    let parent = config.parent().ok_or("缺少配置目录。")?;
    fs::create_dir_all(parent).map_err(error)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(error)?;
    temp.write_all(directory.as_bytes()).map_err(error)?;
    temp.persist(config).map_err(error)?;
    PEOPLE_GENERATION.fetch_add(1, Ordering::Relaxed);
    LOADED.clear()?;
    device::notify(app);
    drop(task);
    status_for(app, catalog::active(ModelKind::People))
}
pub(crate) fn cancel_install() {
    CANCEL.store(true, Ordering::Relaxed);
}
pub(crate) fn install_spec(
    app: &AppHandle,
    spec: &'static ModelSpec,
    source: Source,
    package: Option<&Path>,
    channel: &Channel<InstallProgress>,
) -> Result<ModelStatus, String> {
    let task = TASK.try_lock().map_err(|_| "人物模型安装正在运行。")?;
    CANCEL.store(false, Ordering::Relaxed);
    let base = selected(app)?.ok_or("请先选择人物模型安装目录。")?;
    let _index = if spec.id == catalog::active(ModelKind::People).id {
        Some(crate::library::people::stop_and_wait()?)
    } else {
        None
    };
    packages::install(
        &base,
        spec.id,
        &spec.assets,
        &CANCEL,
        source,
        package,
        channel,
        include_str!("../../../scripts/PEOPLE-MODEL-NOTICES.md"),
        || {
            device::initialize(app)?;
            FaceRuntime::load_spec(&base.join(format!(".{}.partial", spec.id)), spec)
        },
        || {
            if spec.id == catalog::active(ModelKind::People).id {
                LOADED.clear()?;
                device::notify(app);
            }
            Ok(())
        },
    )?;
    drop(_index);
    drop(task);
    status_for(app, spec)
}
pub(crate) fn activate(app: &AppHandle, spec: &'static ModelSpec) -> Result<ModelStatus, String> {
    let task = TASK.try_lock().map_err(|_| "请等待人物模型安装结束。")?;
    let _index = crate::library::people::stop_and_wait()?;
    let base = selected(app)?.ok_or("请先选择人物模型目录并安装模型。")?;
    let loaded = Loaded::verified(app, &base, spec, FaceRuntime::load_with_device)?;
    {
        let _edits = crate::library::people::lock_edits()?;
        model::persist_choice(app, spec)?;
        PEOPLE_GENERATION.fetch_add(1, Ordering::Relaxed);
        LOADED.publish(app, loaded)?;
    }
    drop(task);
    status_for(app, spec)
}
#[cfg(test)]
pub(crate) fn test_install(base: &Path, package: &Path) -> Result<Arc<FaceRuntime>, String> {
    let spec = catalog::default_model(ModelKind::People);
    let (_, runtime) = packages::install(
        base,
        spec.id,
        &spec.assets,
        &AtomicBool::new(false),
        Source::Official,
        Some(package),
        &Channel::new(|_| Ok(())),
        include_str!("../../../scripts/PEOPLE-MODEL-NOTICES.md"),
        || FaceRuntime::load_spec(&base.join(format!(".{}.partial", spec.id)), spec).map(Arc::new),
        || Ok(()),
    )?;
    Ok(runtime)
}
