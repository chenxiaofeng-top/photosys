//! A single ordered decode pass for two independently resumable index writers.
use super::{Item, Scan, ai_search, people, scan};
use crate::ai::{
    self, ModelKind, error,
    faces::FaceRuntime,
    indexing::{Active, ActiveJob, Decoded, Job, Mode, Run, Stage},
    inference::Runtime,
};
use serde::Serialize;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
};
use tauri::{AppHandle, ipc::Channel};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Outcome {
    pub(super) content: ai_search::IndexStatus,
    pub(super) people: people::IndexStatus,
    pub(super) content_error: Option<String>,
    pub(super) people_error: Option<String>,
}

// File IDs index an immutable Scan, including the stamp verified by decode().
// Include rotation too: the two writers can snapshot rotations at different times.
type Key = (usize, u16);
type Frame = (Key, Result<Decoded, String>);

pub(super) struct Stream {
    plan: Option<mpsc::Sender<Vec<Key>>>,
    frames: Receiver<Frame>,
}

impl Stream {
    pub(super) fn submit(&mut self, jobs: &[(&Item, Vec<u8>, u16)]) -> Result<(), String> {
        self.plan
            .take()
            .expect("one plan per writer")
            .send(
                jobs.iter()
                    .map(|(item, _, rotation)| (item.file.id, *rotation))
                    .collect(),
            )
            .map_err(|_| "联合解码任务已停止。".to_owned())
    }

    pub(super) fn receive(
        &mut self,
        item: &Item,
        rotation: u16,
        cancel: &AtomicBool,
        run: &Run,
    ) -> Option<Result<Decoded, String>> {
        // The decoder can spend minutes finishing the other stream. Do not
        // wait for its sender to close when only this writer was stopped.
        let frame = run.measure(Stage::DecodeWait, || {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    break None;
                }
                match self
                    .frames
                    .recv_timeout(std::time::Duration::from_millis(25))
                {
                    Ok(frame) => break Some(frame),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                }
            }
        })?;
        assert_eq!(frame.0, (item.file.id, rotation));
        Some(frame.1)
    }
}

pub(super) struct Input {
    active: ActiveJob<'static>,
    stream: Stream,
}

pub(super) fn input(
    joint: Option<Input>,
    run: &Run,
    active: &'static Active,
    scan_id: u64,
) -> Result<(Mode, ActiveJob<'static>, Option<Stream>), String> {
    match joint {
        Some(input) => Ok((Mode::Paired, input.active, Some(input.stream))),
        None => Ok((run.mode.for_active_models(), active.start(scan_id)?, None)),
    }
}

struct Writer {
    job: Arc<Job>,
    plan: Receiver<Vec<Key>>,
    frames: SyncSender<Frame>,
}

impl Writer {
    fn new(active: ActiveJob<'static>) -> (Self, Input) {
        let (submit, plan) = mpsc::channel();
        // Backpressure applies before preprocessing, not just at inference.
        // Decoded retains its image permit until the last consumer drops it.
        let (frames, receive) = mpsc::sync_channel(1);
        let job = active.job.clone();
        (
            Self { job, plan, frames },
            Input {
                active,
                stream: Stream {
                    plan: Some(submit),
                    frames: receive,
                },
            },
        )
    }

    fn cancelled(&self) -> bool {
        self.job.cancel.load(Ordering::Relaxed)
    }
}

fn dispatch(
    scan: &Scan,
    content: Writer,
    people: Writer,
    content_run: &Run,
    people_run: &Run,
) -> Result<(), String> {
    // An empty, failed or cancelled writer drops its plan sender before returning.
    let mut left = content
        .plan
        .recv()
        .unwrap_or_default()
        .into_iter()
        .peekable();
    let mut right = people
        .plan
        .recv()
        .unwrap_or_default()
        .into_iter()
        .peekable();
    let access = scan.ai_decodes.join(Mode::Paired)?;
    loop {
        let a = left.peek().copied().filter(|_| !content.cancelled());
        let b = right.peek().copied().filter(|_| !people.cancelled());
        let Some(key) = a.into_iter().chain(b).min() else {
            break;
        };
        let item = scan.item(key.0)?;
        let decode = |writer: &Writer, run: &Run| {
            ai_search::decode_with_slot(scan, item, &access, &writer.job.cancel, run)
        };
        let mut frame = if a == Some(key) {
            left.next();
            decode(&content, content_run)
        } else {
            None
        };
        if b == Some(key) {
            right.next();
            // A stopped owner may have cancelled FFmpeg while the other writer
            // still needs the photo. Never persist that cancellation as an error.
            if frame.is_none() || (content.cancelled() && matches!(frame, Some(Err(_)))) {
                frame = decode(&people, people_run);
            } else {
                people_run.count_decode(true);
            }
        }
        let Some(frame) = frame else { continue };
        if a == Some(key)
            && !content.cancelled()
            && content.frames.send((key, frame.clone())).is_err()
        {
            content.job.cancel.store(true, Ordering::Relaxed);
        }
        if b == Some(key) && !people.cancelled() && people.frames.send((key, frame)).is_err() {
            people.job.cancel.store(true, Ordering::Relaxed);
        }
    }
    Ok(())
}

fn finish<T>(
    result: Result<T, String>,
    initial: T,
    refresh: impl FnOnce() -> Result<T, String>,
    notify: impl FnOnce(&mut T, &Option<String>),
) -> (T, Option<String>) {
    let (mut status, failure) = match result {
        Ok(status) => (status, None),
        Err(cause) => (refresh().unwrap_or(initial), Some(cause)),
    };
    notify(&mut status, &failure);
    (status, failure)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update_with_runs(
    scan_id: u64,
    automatic: bool,
    content_progress: &Channel<ai_search::IndexStatus>,
    people_progress: &Channel<people::IndexStatus>,
    content_run: &Run,
    people_run: &Run,
    load_content: impl FnOnce() -> Result<Arc<Runtime>, String> + Send,
    load_people: impl FnOnce() -> Result<Arc<FaceRuntime>, String> + Send,
) -> Result<Outcome, String> {
    let scan = scan(scan_id)?;
    // Reserve both writers before enabling either index. Do not queue behind a
    // model switch or an existing manual/automatic job.
    let mut content_lock = Some(ai_search::SERIAL.try_lock().map_err(|_| "内容索引正忙。")?);
    let mut people_lock = Some(people::SERIAL.try_lock().map_err(|_| "人物索引正忙。")?);
    let initial_content = ai_search::status(scan_id)?;
    let initial_people = people::status(scan_id)?;
    if !initial_content.writable || !initial_people.writable {
        return Err("当前相册无法同时写入内容和人物索引。".into());
    }
    let (content_writer, content_input) = Writer::new(ai_search::ACTIVE.start(scan_id)?);
    let (people_writer, people_input) = Writer::new(people::ACTIVE.start(scan_id)?);
    thread::scope(|scope| {
        let (content_done, done) = mpsc::channel();
        let people_done = content_done.clone();
        let content = scope.spawn(move || {
            let result = ai_search::update_reserved(
                initial_content.clone(),
                automatic,
                content_progress,
                content_run,
                load_content,
                Some(content_input),
            );
            let result = finish(
                result,
                initial_content,
                || ai_search::status(scan_id),
                |status, failure| {
                    status.task_error = failure.clone();
                    let _ = content_progress.send(status.clone());
                },
            );
            let _ = content_done.send(ModelKind::Search);
            result
        });
        let people = scope.spawn(move || {
            let result = people::update_reserved(
                initial_people.clone(),
                automatic,
                people_progress,
                people_run,
                load_people,
                Some(people_input),
            );
            let result = finish(
                result,
                initial_people,
                || people::status(scan_id),
                |status, failure| {
                    status.task_error = failure.clone();
                    let _ = people_progress.send(status.clone());
                },
            );
            let _ = people_done.send(ModelKind::People);
            result
        });
        let decoder = scope.spawn(|| {
            dispatch(
                &scan,
                content_writer,
                people_writer,
                content_run,
                people_run,
            )
        });
        // Allow the finished model to be switched while its sibling continues.
        for kind in done {
            match kind {
                ModelKind::Search => drop(content_lock.take()),
                ModelKind::People => drop(people_lock.take()),
            }
        }
        decoder.join().map_err(|_| "联合解码异常结束。")??;
        let (content, content_error) = content.join().map_err(|_| "内容索引异常结束。")?;
        let (people, people_error) = people.join().map_err(|_| "人物索引异常结束。")?;
        Ok(Outcome {
            content,
            people,
            content_error,
            people_error,
        })
    })
}

#[tauri::command]
pub(crate) async fn ai_update_both_indexes(
    app: AppHandle,
    scan_id: u64,
    content_progress: Channel<ai_search::IndexStatus>,
    people_progress: Channel<people::IndexStatus>,
) -> Result<Outcome, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _database = crate::database_access::read()?;
        ai::ensure_both_installed(&app)?;
        update_with_runs(
            scan_id,
            false,
            &content_progress,
            &people_progress,
            &Mode::Paired.into(),
            &Mode::Paired.into(),
            || ai::runtime(&app),
            || ai::people_model::runtime(&app),
        )
    })
    .await
    .map_err(error)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::indexing::Timings;
    use crate::library::{OpenMode, TEST_SESSION, open_directory, session};
    use std::fs;

    #[test]
    fn one_decode_for_matching_photos_and_independent_gaps_and_rotations() {
        let album = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(
                album.path().join(format!("{i}.jpg")),
                include_bytes!("../../tests/fixtures/portrait-reference.jpg"),
            )
            .unwrap();
        }
        let scan = Scan::read(
            1,
            crate::duplicates::Root::new(album.path()).unwrap(),
            |_| {},
        );
        assert_eq!(scan.items.len(), 5);
        // Replacing a file after the scan must fail both consumers without
        // affecting the remaining results.
        fs::write(scan.item_path(3).unwrap(), b"changed").unwrap();
        static A: Active = Active::new();
        static B: Active = Active::new();
        let (l, first) = Writer::new(A.start(1).unwrap());
        let (r, second) = Writer::new(B.start(1).unwrap());
        let (mut left, mut right) = (first.stream, second.stream);
        let jobs = |keys: &[Key]| {
            keys.iter()
                .map(|&(id, rot)| (&scan.items[id], vec![], rot))
                .collect::<Vec<_>>()
        };
        let x = jobs(&[(0, 0), (1, 0), (3, 0), (4, 90)]);
        let y = jobs(&[(0, 0), (2, 90), (3, 0), (4, 0)]);
        left.submit(&x).unwrap();
        right.submit(&y).unwrap();
        let run = Run {
            mode: Mode::Paired,
            timings: Some(Timings::default()),
        };
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| dispatch(&scan, l, r, &run, &run).unwrap());
            let receive = |stream: &mut Stream, jobs: Vec<(&Item, Vec<u8>, u16)>| {
                jobs.into_iter()
                    .map(|(item, _, rotation)| {
                        let image = stream.receive(item, rotation, &cancel, &run).unwrap();
                        assert_eq!(image.is_ok(), item.file.id != 3);
                        image.ok().map(|frame| frame.image().as_ptr() as usize)
                    })
                    .collect::<Vec<_>>()
            };
            let handle = scope.spawn(move || receive(&mut left, x));
            let other = receive(&mut right, y);
            assert_eq!(handle.join().unwrap()[0], other[0]);
        });
        assert_eq!(run.timings.unwrap().measurements().decodes, [6, 2]);
    }

    #[test]
    fn empty_jobs_prune_without_loading_and_busy_indexes_are_rejected() {
        let _session = TEST_SESSION.lock().unwrap();
        let album = tempfile::tempdir().unwrap();
        fs::write(album.path().join("clip.mp4"), b"video").unwrap();
        let id = open_directory(album.path().to_str().unwrap(), OpenMode::Select, |_| {})
            .unwrap()
            .scan_id;
        let build = || {
            update_with_runs(
                id,
                false,
                &Channel::new(|_| Ok(())),
                &Channel::new(|_| Ok(())),
                &Mode::Paired.into(),
                &Mode::Paired.into(),
                || panic!("content loaded"),
                || panic!("people loaded"),
            )
        };
        let locked = people::SERIAL.lock().unwrap();
        assert!(build().is_err());
        drop(locked);
        let first = build().unwrap();
        assert!(first.content_error.is_none() && first.people_error.is_none());
        let db = |name: &str| {
            rusqlite::Connection::open(album.path().join(".photosys").join(name)).unwrap()
        };
        let content = db("ai.sqlite");
        let people = db("people.sqlite");
        content
            .execute(
                "INSERT INTO embeddings VALUES (x'01',x'01',0,'v',NULL,'error')",
                [],
            )
            .unwrap();
        people.execute("INSERT INTO media(path,stamp,rotation,version,error) VALUES (x'01',x'01',0,'v','error')", []).unwrap();
        assert!(ai_search::status(id).unwrap().needs_prune);
        assert!(people::status(id).unwrap().needs_prune);
        let second = build().unwrap();
        assert!(second.content_error.is_none() && second.people_error.is_none());
        assert!(!second.content.needs_prune && !second.people.needs_prune);
        for (db, query) in [
            (content, "SELECT COUNT(*) FROM embeddings"),
            (people, "SELECT COUNT(*) FROM media"),
        ] {
            assert_eq!(db.query_row(query, [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        }
        *session().unwrap() = None;
    }
}
