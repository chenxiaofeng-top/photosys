use super::*;
use crate::ai::{
    ModelKind, catalog,
    faces::FaceRuntime,
    indexing::{Measurements, Mode, Run, Stage, Timings},
    inference::{Runtime, initialize_from},
};
use image::{RgbImage, imageops};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::sync::mpsc;

fn filter() -> Filter {
    serde_json::from_value(serde_json::json!({"unknownDate": false, "favoritesOnly": false}))
        .unwrap()
}

fn heic_album(path: &Path, count: usize) {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/portrait-48mp-grid.heic");
    for number in 0..count {
        fs::copy(
            &source,
            path.join(format!("high-resolution-{number:04}.heic")),
        )
        .unwrap();
    }
}

fn fixture_album(path: &Path, portrait: &Path, people: &FaceRuntime, count: usize) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let single = image::open(portrait).unwrap().to_rgb8();
    let detected = people.detect(&single).unwrap();
    let [x, y, width, height] = detected
        .first()
        .expect("portrait fixture needs a face")
        .bbox;
    let edge = ((width.max(height) * 1.35).ceil() as u32).min(single.width().min(single.height()));
    let left = ((x + width / 2.0 - edge as f32 / 2.0).round() as u32).min(single.width() - edge);
    let top = ((y + height / 2.0 - edge as f32 / 2.0).round() as u32).min(single.height() - edge);
    let crop = imageops::crop_imm(&single, left, top, edge, edge).to_image();
    let tile = imageops::resize(&crop, 256, 256, imageops::FilterType::Triangle);
    let mut group = RgbImage::from_pixel(640, 640, image::Rgb([128; 3]));
    for (left, top) in [(32, 32), (352, 32), (32, 352)] {
        imageops::replace(&mut group, &tile, left, top);
    }
    let group_file = path.join("group-00.jpg");
    group.save(&group_file).unwrap();
    let group = image::open(&group_file).unwrap().to_rgb8();
    assert!(
        people.detect(&group).unwrap().len() >= 2,
        "group fixture needs multiple faces"
    );
    let pattern = fixtures.join("portrait-reference.jpg");
    let heic = fixtures.join("portrait-48mp-grid.heic");
    for index in 0..count {
        let (source, stem, extension, number) = match index % 10 {
            0..=2 => (portrait, "portrait", "jpg", (index / 10) * 3 + index % 10),
            3..=5 => (
                &*pattern,
                "pattern",
                "jpg",
                (index / 10) * 3 + index % 10 - 3,
            ),
            6..=8 => (
                &*group_file,
                "group",
                "jpg",
                (index / 10) * 3 + index % 10 - 6,
            ),
            _ => (&*heic, "high-resolution", "heic", index / 10),
        };
        if stem != "group" || number != 0 {
            fs::copy(source, path.join(format!("{stem}-{number:02}.{extension}"))).unwrap();
        }
    }
}

fn initialize_cpu() {
    let runtime_file = if cfg!(windows) {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    };
    initialize_from(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries/onnxruntime")
            .join(std::env::consts::ARCH)
            .join(runtime_file),
    )
    .unwrap();
}

fn cpu_models(root: &Path) -> (Runtime, FaceRuntime) {
    initialize_cpu();
    (
        Runtime::load(&root.join(crate::ai::MODEL_ID)).unwrap(),
        FaceRuntime::load(&root.join("yunet-sface-fp32-v1")).unwrap(),
    )
}

fn benchmark_device(gpu: bool) -> crate::ai::device::SessionDevice {
    if gpu {
        #[cfg(all(windows, target_arch = "x86_64"))]
        return crate::ai::device_tests::directml_device();
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        panic!("DirectML benchmark requires Windows x64");
    }
    initialize_cpu();
    crate::ai::device::SessionDevice::cpu()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Workload {
    Search,
    People,
    Both,
}

struct JobResult {
    counts: [usize; 3],
    elapsed: Duration,
    stages: Measurements,
}

#[cfg(windows)]
fn process_cpu_seconds() -> f64 {
    use windows::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // The current-process pseudo handle is valid for the duration of this call.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .unwrap();
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 / 1e7
}

fn index(
    id: u64,
    mode: Mode,
    automatic: bool,
    search: Option<&Arc<Runtime>>,
    people: Option<&Arc<FaceRuntime>>,
    workload: Workload,
) -> (JobResult, JobResult) {
    let search_run = Run {
        mode,
        timings: Some(Timings::default()),
    };
    let people_run = Run {
        mode,
        timings: Some(Timings::default()),
    };
    let index_search = || {
        let started = Instant::now();
        let _database = crate::database_access::read().unwrap();
        let status = ai_search::update_with_run(
            id,
            automatic,
            &Channel::new(|_| Ok(())),
            &search_run,
            || Ok(search.unwrap().clone()),
        )
        .unwrap();
        (
            [status.indexed, status.failed, status.reused],
            started.elapsed(),
        )
    };
    let index_people = || {
        let started = Instant::now();
        let _database = crate::database_access::read().unwrap();
        let status = people::update_with_run(
            id,
            automatic,
            &Channel::new(|_| Ok(())),
            &people_run,
            || Ok(people.unwrap().clone()),
        )
        .unwrap();
        (
            [status.indexed, status.failed, status.reused],
            started.elapsed(),
        )
    };
    let ((search, search_elapsed), (people, people_elapsed)) = match workload {
        Workload::Search => (index_search(), ([0; 3], Duration::ZERO)),
        Workload::People => (([0; 3], Duration::ZERO), index_people()),
        Workload::Both if mode == Mode::Paired => {
            let started = Instant::now();
            let _database = crate::database_access::read().unwrap();
            let result = joint_index::update_with_runs(
                id,
                automatic,
                &Channel::new(|_| Ok(())),
                &Channel::new(|_| Ok(())),
                &search_run,
                &people_run,
                || Ok(search.unwrap().clone()),
                || Ok(people.unwrap().clone()),
            )
            .unwrap();
            assert_eq!(result.content_error, None);
            assert_eq!(result.people_error, None);
            // Both streams share the same wall clock in this mode.
            let elapsed = started.elapsed();
            let content = result.content;
            let people = result.people;
            (
                ([content.indexed, content.failed, content.reused], elapsed),
                ([people.indexed, people.failed, people.reused], elapsed),
            )
        }
        Workload::Both if matches!(mode, Mode::ConcurrentCpu | Mode::ConcurrentDirectMl) => {
            thread::scope(|scope| {
                let worker = scope.spawn(index_people);
                (index_search(), worker.join().unwrap())
            })
        }
        Workload::Both => (index_search(), index_people()),
    };
    (
        JobResult {
            counts: search,
            elapsed: search_elapsed,
            stages: search_run.timings.unwrap().measurements(),
        },
        JobResult {
            counts: people,
            elapsed: people_elapsed,
            stages: people_run.timings.unwrap().measurements(),
        },
    )
}

fn p95(samples: &mut [f64]) -> f64 {
    assert!(!samples.is_empty());
    samples.sort_by(f64::total_cmp);
    samples[(samples.len() * 95).div_ceil(100) - 1]
}

fn foreground(scan: Arc<Scan>, search: &Runtime, stop: mpsc::Receiver<()>) -> (Vec<f64>, Vec<f64>) {
    let mut preview_ids: Vec<_> = scan
        .items
        .iter()
        .filter(|item| {
            item.preview_available
                && item.kind == Kind::Photo
                && item.file.relative.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
                })
        })
        .map(|item| item.file.id)
        .collect();
    if preview_ids.is_empty() {
        preview_ids.extend(
            scan.items
                .iter()
                .filter(|item| item.preview_available && item.kind == Kind::Photo)
                .map(|item| item.file.id),
        );
    }
    let mut preview_times = Vec::new();
    let mut search_times = Vec::new();
    let mut query = ai_search::benchmark_search(search, scan.id, filter());
    for (preview_id, text) in preview_ids
        .into_iter()
        .cycle()
        .zip(["人像", "红蓝方格", "三个人"].into_iter().cycle())
    {
        let started = Instant::now();
        if scan.preview(preview_id, false).is_ok() {
            preview_times.push(started.elapsed().as_secs_f64() * 1000.);
        }
        let started = Instant::now();
        query(text).unwrap();
        search_times.push(started.elapsed().as_secs_f64() * 1000.);
        if !matches!(
            stop.recv_timeout(Duration::from_millis(30)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
    (preview_times, search_times)
}

fn snapshot(data: &Path, workload: Workload) -> (usize, String) {
    let mut hash = Sha256::new();
    if workload != Workload::People {
        let search = Connection::open(data.join("ai.sqlite")).unwrap();
        let mut statement = search
            .prepare("SELECT path,vector FROM embeddings ORDER BY path")
            .unwrap();
        for row in statement
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
            })
            .unwrap()
        {
            let (path, vector) = row.unwrap();
            hash.update(path);
            hash.update(vector.as_deref().unwrap_or(b"failed"));
        }
    }
    if workload == Workload::Search {
        return (0, format!("{:x}", hash.finalize()));
    }
    let people = Connection::open(data.join("people.sqlite")).unwrap();
    let mut statement = people
        .prepare("SELECT path,person_id,vector,bbox,confidence,thumbnail FROM faces WHERE active=1 ORDER BY path,id")
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, f64>(4)?,
                row.get::<_, Vec<u8>>(5)?,
            ))
        })
        .unwrap();
    let mut faces = 0;
    for row in rows {
        let (path, person, vector, bbox, confidence, thumbnail) = row.unwrap();
        hash.update(path);
        hash.update(person.unwrap_or_default().to_le_bytes());
        hash.update(vector.unwrap_or_default());
        hash.update(bbox.as_bytes());
        hash.update(confidence.to_le_bytes());
        hash.update(thumbnail);
        faces += 1;
    }
    (faces, format!("{:x}", hash.finalize()))
}

fn album_manifest(scan: &Scan) -> Vec<(String, String)> {
    let mut photos: Vec<_> = scan
        .items
        .iter()
        .filter(|item| item.kind == Kind::Photo && item.preview_available)
        .map(|item| {
            let stamp = item.file.stamp.cache_key();
            (
                item.file.path_label(),
                format!("{:x}", Sha256::digest(&stamp)),
            )
        })
        .collect();
    photos.sort_unstable();
    photos
}

fn select_benchmark_model(kind: ModelKind, name: &str) -> &'static catalog::ModelSpec {
    let model = std::env::var(name)
        .map(|id| catalog::find(kind, &id).unwrap())
        .unwrap_or_else(|_| catalog::default_model(kind));
    catalog::select(model);
    model
}

#[test]
#[ignore = "requires installed models; run in release mode in a separate process per configuration"]
fn benchmark_index_pipeline() {
    let _session = TEST_SESSION.lock().unwrap();
    let models = PathBuf::from(std::env::var_os("PHOTOSYS_MODEL_OPTIONS_DIR").unwrap());
    let real_album = std::env::var_os("PHOTOSYS_AI_BENCHMARK_ALBUM").map(PathBuf::from);
    let data_parent = real_album.as_ref().map(|album| {
        let parent = PathBuf::from(std::env::var_os("PHOTOSYS_AI_BENCHMARK_OUTPUT").unwrap())
            .canonicalize()
            .unwrap();
        assert!(!parent.starts_with(album.canonicalize().unwrap()));
        parent
    });
    let heic_only = match std::env::var("PHOTOSYS_AI_BENCHMARK_FIXTURE").as_deref() {
        Ok("heic") => true,
        Ok("mixed") | Err(_) => false,
        _ => panic!("Set PHOTOSYS_AI_BENCHMARK_FIXTURE to mixed or heic"),
    };
    assert!(
        !heic_only || real_album.is_none(),
        "Choose a real album or a HEIC fixture"
    );
    let with_foreground = match std::env::var("PHOTOSYS_AI_BENCHMARK_FOREGROUND").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        Err(_) => real_album.is_none() && !heic_only,
        _ => panic!("Set PHOTOSYS_AI_BENCHMARK_FOREGROUND to 0 or 1"),
    };
    let portrait = (real_album.is_none() && !heic_only)
        .then(|| PathBuf::from(std::env::var_os("PHOTOSYS_MODEL_OPTIONS_PORTRAIT").unwrap()));
    let search_model =
        select_benchmark_model(ModelKind::Search, "PHOTOSYS_AI_BENCHMARK_SEARCH_MODEL");
    let people_model =
        select_benchmark_model(ModelKind::People, "PHOTOSYS_AI_BENCHMARK_PEOPLE_MODEL");
    let gpu = std::env::var("PHOTOSYS_AI_BENCHMARK_BACKEND").as_deref() == Ok("directml");
    let requested_mode = std::env::var("PHOTOSYS_AI_BENCHMARK_MODE").unwrap_or_default();
    let mode = match requested_mode.as_str() {
        "serial" => Mode::Serial,
        "pipeline" => Mode::Pipeline,
        "paired" => Mode::Paired,
        "concurrent" if gpu => Mode::ConcurrentDirectMl,
        "concurrent" => Mode::ConcurrentCpu,
        _ => panic!("Set PHOTOSYS_AI_BENCHMARK_MODE to serial, pipeline, concurrent, or paired"),
    }
    .for_active_models();
    let trials = std::env::var("PHOTOSYS_AI_BENCHMARK_TRIALS")
        .ok()
        .map_or(3, |value| value.parse::<usize>().unwrap());
    assert!(trials > 0);
    let count = std::env::var("PHOTOSYS_AI_BENCHMARK_PHOTOS")
        .ok()
        .map_or(40, |value| value.parse::<usize>().unwrap());
    assert!(count >= 40 && count.is_multiple_of(10));
    let workload = match std::env::var("PHOTOSYS_AI_BENCHMARK_WORKLOAD").as_deref() {
        Ok("search") => Workload::Search,
        Ok("people") => Workload::People,
        Ok("both") | Err(_) => Workload::Both,
        _ => panic!("Set PHOTOSYS_AI_BENCHMARK_WORKLOAD to search, people, or both"),
    };
    assert!(
        mode != Mode::Paired || workload == Workload::Both,
        "paired mode requires both indexes"
    );
    println!(
        "pid={} mode={mode:?} workload={workload:?} synthetic_photos={count} requested_backend={} threads={} search_model={} people_model={} requested_mode={requested_mode}",
        std::process::id(),
        if gpu { "DirectML" } else { "CPU" },
        thread::available_parallelism().unwrap(),
        search_model.id,
        people_model.id,
    );
    let fixture = if real_album.is_some() {
        "real"
    } else if heic_only {
        "heic"
    } else {
        "mixed"
    };
    println!("model_load_started fixture={fixture} foreground={with_foreground}");
    let load_started = Instant::now();
    let device = benchmark_device(gpu);
    let mut verification = Duration::ZERO;
    let mut verify = |spec: &catalog::ModelSpec| {
        let started = Instant::now();
        crate::ai::verify_spec(&models.join(spec.id), spec).unwrap();
        verification += started.elapsed();
    };
    let search = (workload != Workload::People || with_foreground).then(|| {
        verify(search_model);
        Arc::new(
            Runtime::load_with_device(&models.join(search_model.id), search_model, &device)
                .unwrap(),
        )
    });
    let search_load = load_started.elapsed();
    let started = Instant::now();
    // The original mixed fixture needs YuNet to construct and check its group portraits.
    let people = (workload != Workload::Search || portrait.is_some()).then(|| {
        verify(people_model);
        Arc::new(
            FaceRuntime::load_with_device(&models.join(people_model.id), people_model, &device)
                .unwrap(),
        )
    });
    let people_load = started.elapsed();
    let model_load = load_started.elapsed();
    println!(
        "included_asset_verification={:.3}s",
        verification.as_secs_f64()
    );
    println!(
        "model_load_and_warmup={:.3}s search_load={:.3}s people_load={:.3}s search_resident={} people_resident={}",
        model_load.as_secs_f64(),
        search_load.as_secs_f64(),
        people_load.as_secs_f64(),
        search.is_some(),
        people.is_some(),
    );
    let mut totals = Vec::new();
    let mut preview_samples = Vec::new();
    let mut search_samples = Vec::new();
    let mut fingerprint = std::env::var("PHOTOSYS_AI_BENCHMARK_EXPECTED_FINGERPRINT").ok();
    for trial in 1..=trials {
        let synthetic_album = real_album.is_none().then(|| {
            let album = tempfile::tempdir().unwrap();
            if let Some(portrait) = portrait.as_ref() {
                fixture_album(album.path(), portrait, people.as_deref().unwrap(), count);
            } else {
                heic_album(album.path(), count);
            }
            album
        });
        let scan_started = Instant::now();
        let (summary, data) =
            if let Some((album, parent)) = real_album.as_ref().zip(data_parent.as_ref()) {
                let data = parent.join(format!("trial-{trial}"));
                fs::create_dir(&data).expect("The benchmark requires a fresh data directory");
                let mut root = Root::new(album).unwrap();
                root.test_data_directory = Some(data.clone());
                let keys = favorites::initialize(&root).unwrap();
                (open_library(root, keys, |_| {}).unwrap(), data)
            } else {
                let album = synthetic_album.as_ref().unwrap().path();
                (
                    open_directory(album.to_str().unwrap(), OpenMode::Select, |_| {}).unwrap(),
                    album.join(".photosys"),
                )
            };
        let scan_id = summary.scan_id;
        let scanned = scan(scan_id).unwrap();
        let manifest = album_manifest(&scanned);
        let eligible = manifest.len();
        assert!(eligible > 0);
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let manifest_digest = Sha256::digest(&manifest_bytes);
        if real_album.is_some() {
            if let Ok(expected) = std::env::var("PHOTOSYS_AI_BENCHMARK_EXPECTED_MANIFEST") {
                assert_eq!(
                    format!("{manifest_digest:x}"),
                    expected,
                    "Album differs from baseline"
                );
            }
            fs::write(data.join("photos.json"), manifest_bytes).unwrap();
        }
        println!(
            "scan={:.3}s media={} issues={} eligible_photos={eligible} manifest={manifest_digest:x}",
            scan_started.elapsed().as_secs_f64(),
            summary.total,
            summary.issues,
        );
        let measured_index = || {
            println!("index_started trial={trial}");
            #[cfg(windows)]
            let (process_before, codec_before) = (
                process_cpu_seconds(),
                crate::media_codec::benchmark_cpu_micros(),
            );
            let started = Instant::now();
            let statuses = index(
                scan_id,
                mode,
                false,
                search.as_ref(),
                people.as_ref(),
                workload,
            );
            let elapsed = started.elapsed();
            #[cfg(windows)]
            {
                let process = process_cpu_seconds() - process_before;
                let codec =
                    (crate::media_codec::benchmark_cpu_micros() - codec_before) as f64 / 1e6;
                println!(
                    "codec_cpu_seconds={codec:.3} process_cpu_seconds={process:.3} total_cpu_seconds={:.3}",
                    process + codec
                );
            }
            (elapsed, statuses)
        };
        let (elapsed, (search_job, people_job), foreground_samples) = if !with_foreground {
            let (elapsed, statuses) = measured_index();
            (elapsed, statuses, None)
        } else {
            let (signal, stop) = mpsc::channel();
            thread::scope(|scope| {
                let observer =
                    scope.spawn(|| foreground(scanned.clone(), search.as_deref().unwrap(), stop));
                let (elapsed, statuses) = measured_index();
                signal.send(()).unwrap();
                (elapsed, statuses, Some(observer.join().unwrap()))
            })
        };
        println!(
            "index_finished trial={trial} total={:.3}s search={:.3}s people={:.3}s search_counts={:?} people_counts={:?}",
            elapsed.as_secs_f64(),
            search_job.elapsed.as_secs_f64(),
            people_job.elapsed.as_secs_f64(),
            search_job.counts,
            people_job.counts,
        );
        if trial == 1 {
            // Exclude fixture setup and directory scanning from both sides.
            println!(
                "cold_load_plus_first_index={:.3}s warm_first_index={:.3}s",
                (model_load + elapsed).as_secs_f64(),
                elapsed.as_secs_f64()
            );
        }
        let (faces, digest) = snapshot(&data, workload);
        let started = Instant::now();
        let (search_reused, people_reused) = index(
            scan_id,
            mode,
            true,
            search.as_ref(),
            people.as_ref(),
            workload,
        );
        let incremental = started.elapsed();
        for (run, reused) in [(&search_job, &search_reused), (&people_job, &people_reused)] {
            assert_eq!(reused.stages.decodes, [0, 0]);
            assert_eq!(reused.stages.millis[Stage::Inference as usize], 0.);
            assert_eq!(reused.stages.millis[Stage::ModelLoad as usize], 0.);
            let [indexed, failed, reused_before] = run.counts;
            assert_eq!(reused_before, 0);
            assert_eq!(reused.counts, [indexed, failed, indexed]);
        }
        for run in [
            (workload != Workload::People).then_some(&search_job),
            (workload != Workload::Search).then_some(&people_job),
        ]
        .into_iter()
        .flatten()
        {
            assert_eq!(run.counts, [eligible, 0, 0], "incomplete index");
            if real_album.is_none() {
                assert_eq!(run.counts, [count, 0, 0]);
            }
        }
        if real_album.is_some() {
            let current = Scan::read(scan_id, scanned.root.clone(), |_| {});
            assert_eq!(
                manifest,
                album_manifest(&current),
                "Album changed during indexing"
            );
        }
        assert_eq!(
            snapshot(&data, workload),
            (faces, digest.clone()),
            "Index changed during no-op rescan"
        );
        assert!(
            portrait.is_none() || workload == Workload::Search || faces > count * 3 / 10,
            "multiface fixture yielded only {faces} faces"
        );
        if let Some(expected) = &fingerprint {
            assert_eq!(&digest, expected);
        }
        println!(
            "trial {trial}: total={:.3}s unchanged={:.1}ms faces={faces} fingerprint={digest}",
            elapsed.as_secs_f64(),
            incremental.as_secs_f64() * 1000.
        );
        println!(
            "stages ms [decode, prepare, inference, write, group, decode wait, GPU wait, model load]: search {:.1?}, people {:.1?}; decode [actual, reused]: search {:?}, people {:?}",
            search_job.stages.millis,
            people_job.stages.millis,
            search_job.stages.decodes,
            people_job.stages.decodes
        );
        let actual = search_job.stages.decodes[0] + people_job.stages.decodes[0];
        let shared = search_job.stages.decodes[1] + people_job.stages.decodes[1];
        println!("actual_decodes={actual} shared_decodes={shared} unchanged_decodes=0");
        if mode == Mode::Paired {
            assert_eq!(actual, eligible as u64, "expected one decode per photo");
        }
        fingerprint = Some(digest);
        totals.push(elapsed);
        if let Some((preview, queries)) = foreground_samples {
            preview_samples.extend(preview);
            search_samples.extend(queries);
        }
        *session().unwrap() = None;
    }
    totals.sort_unstable();
    println!(
        "median_total={:.3}s preview_p95={:.3}ms search_p95={:.3}ms samples={}",
        totals[totals.len() / 2].as_secs_f64(),
        if preview_samples.is_empty() {
            f64::NAN
        } else {
            p95(&mut preview_samples)
        },
        if search_samples.is_empty() {
            f64::NAN
        } else {
            p95(&mut search_samples)
        },
        search_samples.len()
    );
    let backends = serde_json::json!({
        "search": search.as_ref().map(|s| s.inference_status().unwrap()).unwrap_or_default(),
        "people": people.as_ref().map(|p| p.inference_status().unwrap()).unwrap_or_default(),
    });
    println!("actual_backends={backends}");
    println!(
        "fixed_clip_shape={}",
        search.as_ref().is_some_and(|s| s.uses_fixed_image_shape())
    );
    #[cfg(all(windows, target_arch = "x86_64"))]
    if gpu {
        match (&search, &people) {
            (Some(search), Some(people)) => {
                crate::ai::device_tests::assert_directml_active(search, people)
            }
            (Some(search), None) => assert!(search.uses_directml_for_index().unwrap()),
            (None, Some(people)) => assert!(people.uses_directml_for_index().unwrap()),
            (None, None) => unreachable!(),
        }
    }
    if std::env::var("PHOTOSYS_AI_BENCHMARK_IDLE").as_deref() == Ok("1") {
        use crate::ai::idle::benchmark_release;
        // Give the sampler a stable resident interval and a post-eviction interval.
        let timeout = Duration::from_secs(3);
        let started = Instant::now();
        println!("idle_started timeout_seconds={}", timeout.as_secs());
        let pending = [
            search.map(|runtime| benchmark_release(runtime, timeout)),
            people.map(|runtime| benchmark_release(runtime, timeout)),
        ];
        for release in pending.into_iter().flatten() {
            release
                .recv_timeout(timeout + Duration::from_secs(15))
                .expect("model remained resident");
        }
        println!(
            "idle_released elapsed={:.3}s",
            started.elapsed().as_secs_f64()
        );
        thread::sleep(timeout);
    }
}

#[test]
#[ignore = "requires existing B/16 and SFace in PHOTOSYS_MODEL_OPTIONS_DIR"]
fn paired_cancel_and_resume_reuses_finished_index() {
    let _session = TEST_SESSION.lock().unwrap();
    let models = PathBuf::from(std::env::var_os("PHOTOSYS_MODEL_OPTIONS_DIR").unwrap());
    let (search, people) = cpu_models(&models);
    let (search, people) = (Arc::new(search), Arc::new(people));
    let album = tempfile::tempdir().unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/portrait-reference.jpg");
    let count = 6;
    for photo in 0..count {
        fs::copy(&fixture, album.path().join(format!("{photo}.jpg"))).unwrap();
    }
    let id = open_directory(album.path().to_str().unwrap(), OpenMode::Select, |_| {})
        .unwrap()
        .scan_id;
    let cancel = Channel::new(move |message| {
        if let tauri::ipc::InvokeResponseBody::Json(json) = message {
            let status: serde_json::Value = serde_json::from_str(&json).unwrap();
            if status["running"] == true && status["indexed"] == 1 {
                ai_search::ai_cancel_index(id);
            }
        }
        Ok(())
    });
    let partial = {
        let _database = crate::database_access::read().unwrap();
        joint_index::update_with_runs(
            id,
            false,
            &cancel,
            &Channel::new(|_| Ok(())),
            &Mode::Paired.into(),
            &Mode::Paired.into(),
            || Ok(search.clone()),
            || Ok(people.clone()),
        )
        .unwrap()
    };
    assert_eq!(partial.content_error, None);
    assert_eq!(partial.people_error, None);
    assert_eq!(partial.content.indexed, 1);
    assert_eq!(partial.people.indexed, count);

    // An absent runtime makes a spurious model load during resumption fail this test.
    let data = album.path().join(".photosys");
    let before = snapshot(&data, Workload::People);
    // Failed model initialization must terminate just that channel. The
    // completed side still runs its cleanup and returns all reused photos.
    let failed = joint_index::update_with_runs(
        id,
        false,
        &Channel::new(|_| Ok(())),
        &Channel::new(|_| Ok(())),
        &Mode::Paired.into(),
        &Mode::Paired.into(),
        || Err("model unavailable".into()),
        || panic!("complete people index reloaded"),
    )
    .unwrap();
    assert_eq!(
        failed.content.task_error.as_deref(),
        Some("model unavailable")
    );
    assert_eq!(failed.people_error, None);
    assert_eq!(failed.people.reused, count);
    assert_eq!(failed.content.indexed, 1);
    let (resumed, complete) = index(id, Mode::Paired, true, Some(&search), None, Workload::Both);
    assert_eq!(resumed.counts, [count, 0, 1]);
    assert_eq!(resumed.stages.decodes, [(count - 1) as u64, 0]);
    assert_eq!(complete.counts, [count, 0, count]);
    assert_eq!(complete.stages.decodes, [0, 0]);
    assert_eq!(snapshot(&data, Workload::People), before);
    let (content, faces) = index(id, Mode::Paired, true, None, None, Workload::Both);
    for job in [content, faces] {
        assert_eq!(job.counts, [count, 0, count]);
        assert_eq!(job.stages.decodes, [0, 0]);
    }
    *session().unwrap() = None;
}

#[test]
#[ignore = "requires existing B/16, SFace and a portrait fixture"]
fn maintenance_stops_both_indexes_and_preserves_completed_work() {
    let _session = TEST_SESSION.lock().unwrap();
    let models = PathBuf::from(std::env::var_os("PHOTOSYS_MODEL_OPTIONS_DIR").unwrap());
    let portrait = PathBuf::from(std::env::var_os("PHOTOSYS_MODEL_OPTIONS_PORTRAIT").unwrap());
    let (search, people) = cpu_models(&models);
    let (search, people) = (Arc::new(search), Arc::new(people));
    let album = tempfile::tempdir().unwrap();
    let count = 12;
    for index in 0..count {
        fs::copy(
            &portrait,
            album.path().join(format!("portrait-{index:02}.jpg")),
        )
        .unwrap();
    }
    let backup = tempfile::tempdir().unwrap();
    let zip = backup.path().join("album.zip");
    let id = open_directory(album.path().to_str().unwrap(), OpenMode::Select, |_| {})
        .unwrap()
        .scan_id;

    let (search_partial, people_partial) = thread::scope(|scope| {
        let (send, received) = mpsc::channel();
        let progress = |kind: &'static str| {
            let send = Mutex::new(Some(send.clone()));
            move |message| {
                if let tauri::ipc::InvokeResponseBody::Json(json) = message
                    && serde_json::from_str::<serde_json::Value>(&json).unwrap()["indexed"]
                        .as_u64()
                        .unwrap_or(0)
                        > 0
                    && let Some(send) = send.lock().unwrap().take()
                {
                    send.send(kind).unwrap();
                    // Keep both jobs inside the admission guard until maintenance cancels them.
                    let started = Instant::now();
                    while !crate::database_access::maintenance_pending() {
                        assert!(started.elapsed() < Duration::from_secs(15));
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            }
        };
        let search_progress = Channel::new(progress("search"));
        let people_progress = Channel::new(progress("people"));
        let (search, people) = (&search, &people);
        let search_worker = scope.spawn(move || {
            let _database = crate::database_access::read().unwrap();
            ai_search::update_with_run(
                id,
                false,
                &search_progress,
                &Mode::ConcurrentCpu.into(),
                || Ok(search.clone()),
            )
            .unwrap()
        });
        let people_worker = scope.spawn(move || {
            let _database = crate::database_access::read().unwrap();
            people::update_with_run(
                id,
                false,
                &people_progress,
                &Mode::ConcurrentCpu.into(),
                || Ok(people.clone()),
            )
            .unwrap()
        });
        let first = received.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_ne!(
            first,
            received.recv_timeout(Duration::from_secs(15)).unwrap()
        );
        let _maintenance = crate::database_access::maintenance().unwrap();
        let search = search_worker.join().unwrap();
        let people = people_worker.join().unwrap();
        let album = scan(id).unwrap();
        crate::database_backup::export(&album.root, &zip, |_| {}).unwrap();
        let checked = tempfile::tempdir().unwrap();
        let inspection = crate::database_backup::inspect(&zip, checked.path(), &|_| {}).unwrap();
        people::close_reader().unwrap();
        ai_search::close_reader().unwrap();
        crate::database_backup::restore(
            &album.root,
            &zip,
            &inspection.fingerprint,
            "restore-backup-12345678-1234-1234-1234-123456789abc",
            |_| {},
            |_| Ok(()),
        )
        .unwrap();
        invalidate().unwrap();
        (search.indexed, people.indexed)
    });
    assert!((1..count).contains(&search_partial));
    assert!((1..count).contains(&people_partial));
    assert!(scan(id).is_err());
    let id = open_directory(album.path().to_str().unwrap(), OpenMode::Select, |_| {})
        .unwrap()
        .scan_id;
    let (search_done, people_done) = index(
        id,
        Mode::ConcurrentCpu,
        true,
        Some(&search),
        Some(&people),
        Workload::Both,
    );
    assert_eq!(search_done.counts, [count, 0, search_partial]);
    assert_eq!(people_done.counts, [count, 0, people_partial]);
    *session().unwrap() = None;
}
