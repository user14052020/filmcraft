//! Optional local speech cleanup. Background workers write new source WAVs; an explicit Apply
//! commits their references as one undo step. Originals are never overwritten. The media pool
//! replaces audio at the source level, including all timeline usages, export and transcription.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use filmcraft_project::{AudioCleanup, ItemId, ItemKind, MediaRef, Project};
use serde_json::{Value, json};

use crate::commands::{CommandSpec, always, bad, str_p};
use crate::media_pool::cleanup_source_key;
use crate::{Job, Result, Session};

const RATE: u32 = 48_000;
const MAX_FRAMES: u64 = 48_000 * 21_600;
const MAX_WAV_BYTES: u64 = 2 * 1024 * 1024 * 1024;
type Outputs = Vec<(ItemId, AudioCleanup)>;

pub struct PendingCleanup {
    pub job: u64,
    pub backend: String,
    pub applied: bool,
    snapshot: Arc<Project>,
    outputs: Arc<Mutex<Option<Outputs>>>,
    source_stamps: BTreeMap<ItemId, (u64, Option<std::time::SystemTime>)>,
    items: Vec<ItemId>,
    /// Applying a newer result permanently retires older results for those sources. Undo is
    /// handled by project history, not by resurrecting an earlier job's Apply button.
    superseded_items: BTreeSet<ItemId>,
}

#[derive(Default)]
struct Applicability {
    finished: bool,
    error: Option<String>,
    applicable: Vec<ItemId>,
    candidates: Vec<ItemId>,
    stale_count: usize,
    superseded_count: usize,
    ready: bool,
    reason: Option<&'static str>,
}

/// Pure project-state inspection: no file probing on the UI thread. Each source chooses the
/// newest successful result whose starting state is still current. A failed newer job cannot
/// displace an older good result, and an overlapping batch can retain its other sources.
fn applicability(s: &Session) -> BTreeMap<u64, Applicability> {
    let mut states = BTreeMap::new();
    let mut newest = BTreeMap::new();
    for pending in &s.audio_cleanup_jobs {
        let mut state = Applicability::default();
        let ready = s.jobs.iter().find(|job| job.id == pending.job).is_some_and(|job| {
            let result = job.result.lock().unwrap_or_else(|e| e.into_inner());
            state.finished = result.is_some();
            state.error = result.as_ref().and_then(|result| result.as_ref().err()).cloned();
            let cancelled = job.progress.cancel.load(Ordering::Relaxed);
            if cancelled && state.finished && state.error.is_none() {
                state.error = Some("Speech cleanup cancelled; original audio kept".into());
            }
            !cancelled && result.as_ref().is_some_and(|result| result.is_ok())
        });
        state.ready = ready && !pending.applied;
        if state.ready {
            let outputs = pending.outputs.lock().unwrap_or_else(|e| e.into_inner());
            if !Arc::ptr_eq(&pending.snapshot, &s.project) && !s.history.undo.iter().any(|(_, project)| Arc::ptr_eq(project, &pending.snapshot)) {
                state.stale_count = pending.items.len();
                state.reason = Some("The original project state is no longer active; run cleanup again.");
            } else if let Some(outputs) = outputs.as_ref() {
                for (id, clean) in outputs {
                    if pending.superseded_items.contains(id) {
                        state.superseded_count += 1;
                        continue;
                    }
                    let current = s.project.resolve_media(*id).is_some_and(|(root, media, _)| {
                        root == *id && !media.offline && clean.source_key == cleanup_source_key(media)
                            && s.project.audio_cleanups.get(id) == pending.snapshot.audio_cleanups.get(id)
                    });
                    if current {
                        state.candidates.push(*id);
                        newest.entry(*id).and_modify(|job: &mut u64| *job = (*job).max(pending.job)).or_insert(pending.job);
                    } else {
                        state.stale_count += 1;
                        state.reason = Some("The source or its applied cleanup changed; run cleanup again.");
                    }
                }
            } else {
                state.stale_count = pending.items.len();
                state.reason = Some("The cleanup result is no longer available; run cleanup again.");
            }
        }
        states.insert(pending.job, state);
    }
    for (job, state) in &mut states {
        for id in &state.candidates {
            if newest.get(id) == Some(job) {
                state.applicable.push(*id);
            } else {
                state.superseded_count += 1;
            }
        }
        if state.ready && state.applicable.is_empty() && state.superseded_count > 0 && state.reason.is_none() {
            state.reason = Some("A newer cleanup result has replaced this result.");
        } else if !state.applicable.is_empty() && (state.superseded_count > 0 || state.stale_count > 0) {
            state.reason = Some("Only the listed sources will be applied; other sources have newer results or have changed.");
        }
    }
    states
}

fn item_names(s: &Session, pending: &PendingCleanup, items: &[ItemId]) -> Vec<Value> {
    items.iter().map(|id| json!({"item": id.0, "name": s.project.item(*id).or_else(|| pending.snapshot.item(*id)).map(|item| &item.name)})).collect()
}

fn backend_ok(backend: &str) -> bool {
    matches!(backend, "deepfilternet" | "resemble-denoise" | "resemble-enhance")
}

fn tools_dir(s: &Session) -> PathBuf {
    let configured = s.prefs.media_analysis.cleanup_tools_dir.trim();
    if !configured.is_empty() { return PathBuf::from(configured); }
    s.prefs_path.as_deref().and_then(Path::parent).map(Path::to_path_buf)
        .or_else(crate::autosave::default_data_dir)
        .unwrap_or_else(|| crate::temp_dir().join("FilmCraft")).join("audio-cleanup")
}

fn tools_ready(dir: &Path, backend: &str) -> bool {
    let environment = if backend == "deepfilternet" { "deepfilternet" } else { "resemble" };
    cfg!(not(target_arch = "wasm32")) && backend_ok(backend)
        && dir.join("run-cleanup").is_file() && dir.join("cleanup.py").is_file()
        && dir.join("models/manifest.json").is_file()
        && dir.join("venvs").join(environment).join("bin/python").is_file()
}

fn selected(s: &Session, params: &Value) -> Vec<ItemId> {
    let Some(sequence) = s.active_sequence() else { return Vec::new() };
    crate::essential_sound::targets(s, params).into_iter()
        .filter_map(|clip| sequence.find_item(clip))
        .filter_map(|(_, clip)| s.project.resolve_media(clip.item).map(|(id, _, _)| id))
        .collect::<BTreeSet<_>>().into_iter().collect()
}

fn selection_params(params: &Value, command: &str) -> Result<()> {
    if let Some(clips) = params.get("clips") {
        let clips = clips.as_array().ok_or_else(|| bad(command, "clips must be an array of clip IDs"))?;
        if clips.len() > 4096 || clips.iter().any(|clip| clip.as_u64().is_none()) {
            return Err(bad(command, "clips must contain at most 4096 unsigned clip IDs"));
        }
    }
    if params.get("clip").is_some_and(|clip| clip.as_u64().is_none()) { return Err(bad(command, "clip must be an unsigned clip ID")); }
    Ok(())
}

// A locked nested sequence clip also protects the sources heard through that clip.
fn contains_source(project: &Project, item: ItemId, roots: &BTreeSet<ItemId>, seen: &mut BTreeSet<ItemId>, depth: usize) -> bool {
    if let Some((id, _, _)) = project.resolve_media(item) { return roots.contains(&id); }
    if depth >= 32 { return true; }
    if !seen.insert(item) { return false; }
    project.sequence(item).is_some_and(|seq| seq.audio_tracks.iter().flat_map(|t| &t.items)
        .any(|clip| contains_source(project, clip.item, roots, seen, depth + 1)))
}

fn unlocked(project: &Project, items: &[ItemId], command: &str) -> Result<()> {
    let roots: BTreeSet<_> = items.iter().copied().collect();
    for item in project.items.values() {
        let ItemKind::Sequence(sequence) = &item.kind else { continue };
        for track in sequence.audio_tracks.iter().filter(|track| track.locked) {
            if track.items.iter().any(|clip| contains_source(project, clip.item, &roots, &mut BTreeSet::new(), 0)) {
                return Err(bad(command, format!("This source is used on locked audio track '{}' in '{}'. Unlock that track first; cleanup changes all usages of the source.", track.name, item.name)));
            }
        }
    }
    Ok(())
}

fn inspect(s: &mut Session, params: &Value) -> Result<Value> {
    selection_params(params, "audioCleanup.inspect")?;
    let items: Vec<Value> = selected(s, params).iter().map(|id| {
        let clean = s.project.audio_cleanups.get(id);
        json!({"item": id.0, "name": s.project.item(*id).map(|i| &i.name),
            "backend": clean.map(|c| &c.backend), "path": clean.map(|c| &c.path), "enabled": clean.is_some()})
    }).collect();
    let states = applicability(s);
    let jobs: Vec<Value> = s.audio_cleanup_jobs.iter().filter_map(|pending| {
        let job = s.jobs.iter().find(|j| j.id == pending.job)?;
        let state = states.get(&pending.job)?;
        // Completion and applicability come from the same observation; a worker finishing
        // during this inspection must not leave a ready row without its Apply button.
        Some(json!({"job": job.id, "finished": state.finished, "applied": pending.applied,
            "backend": pending.backend, "error": state.error, "progress": job.progress.fraction(),
            "applicable": !state.applicable.is_empty(),
            "superseded": state.ready && state.applicable.is_empty() && state.superseded_count > 0,
            "stale": state.ready && state.applicable.is_empty() && state.stale_count > 0,
            "reason": state.reason, "items": item_names(s, pending, &pending.items),
            "applicableItems": item_names(s, pending, &state.applicable),
            "status": job.progress.status.lock().unwrap_or_else(|e| e.into_inner()).clone()}))
    }).collect();
    let dir = tools_dir(s);
    Ok(json!({"items": items, "jobs": jobs, "toolsDir": dir.to_string_lossy(),
        "toolsReady": tools_ready(&dir, &s.prefs.media_analysis.cleanup_backend)}))
}

fn apply(s: &mut Session, params: &Value) -> Result<Value> {
    let command = "audioCleanup.apply";
    let job_id = params.get("job").and_then(Value::as_u64).ok_or_else(|| bad(command, "need a job ID"))?;
    let index = s.audio_cleanup_jobs.iter().position(|p| p.job == job_id).ok_or_else(|| bad(command, "cleanup job not found"))?;
    let pending = &s.audio_cleanup_jobs[index];
    if pending.applied { return Err(bad(command, "this cleanup job was already applied; use Undo/Redo to restore it")); }
    let job = s.jobs.iter().find(|j| j.id == job_id).ok_or_else(|| bad(command, "cleanup job not found"))?;
    match job.result.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(Ok(_)) => {},
        Some(Err(error)) => return Err(bad(command, error.clone())),
        None => return Err(bad(command, "cleanup is still running")),
    }
    if job.progress.cancel.load(Ordering::Relaxed) { return Err(bad(command, "cleanup was cancelled")); }
    let states = applicability(s);
    let state = states.get(&job_id).ok_or_else(|| bad(command, "cleanup job not found"))?;
    if state.applicable.is_empty() {
        return Err(bad(command, state.reason.unwrap_or("this cleanup result cannot be applied; run cleanup again")));
    }
    let mut outputs = pending.outputs.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or_else(|| bad(command, "cleanup produced no output"))?;
    outputs.retain(|(id, _)| state.applicable.contains(id));
    let items: Vec<ItemId> = outputs.iter().map(|(id, _)| *id).collect();
    unlocked(&s.project, &items, command)?;
    for (id, clean) in &outputs {
        let (_, media, _) = s.project.resolve_media(*id).ok_or_else(|| bad(command, "original media was removed"))?;
        if media.offline || clean.source_key != cleanup_source_key(media) || s.project.audio_cleanups.get(id) != pending.snapshot.audio_cleanups.get(id) {
            return Err(bad(command, "original media or its cleanup changed while the job ran; run cleanup again"));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let MediaRef::File { path } = &media.media {
            let stamp = native::source_stamp(path).map_err(|e| bad(command, e))?;
            if pending.source_stamps.get(id) != Some(&stamp) {
                return Err(bad(command, "original file changed on disk while cleanup ran; run cleanup again"));
            }
        }
        // Opening is header-only with the native WAV reader. Fail before mutating the project.
        validate_output(&s.media, &*s.services, clean).map_err(|e| bad(command, e))?;
    }
    s.edit("Apply Speech Cleanup", |project, _| {
        for (id, clean) in &outputs { project.audio_cleanups.insert(*id, clean.clone()); }
        Ok(())
    })?;
    s.audio_cleanup_jobs[index].applied = true;
    for older in s.audio_cleanup_jobs.iter_mut().filter(|pending| pending.job < job_id) {
        for id in &items {
            if older.items.contains(id) { older.superseded_items.insert(*id); }
        }
    }
    for id in &items { s.media.remove(*id); }
    Ok(json!({"job": job_id, "items": items.iter().map(|id| id.0).collect::<Vec<_>>()}))
}

fn restore(s: &mut Session, params: &Value) -> Result<Value> {
    let command = "audioCleanup.restore";
    selection_params(params, command)?;
    let items = selected(s, params);
    if items.is_empty() { return Err(bad(command, "select one or more audio clips")); }
    unlocked(&s.project, &items, command)?;
    s.edit("Restore Original Audio", |project, _| {
        for id in &items { project.audio_cleanups.remove(id); }
        Ok(())
    })?;
    for id in &items { s.media.remove(*id); }
    Ok(json!({"items": items.iter().map(|id| id.0).collect::<Vec<_>>()}))
}

fn validate_output(pool: &crate::media_pool::MediaPool, services: &dyn crate::Services, clean: &AudioCleanup) -> std::result::Result<(), String> {
    let audio = pool.open_file(&clean.path, services).map_err(|e| format!("Cannot open cleaned audio {}: {e}", clean.path))?;
    if audio.info().audio_streams.len() != 1
        || !audio.info().audio().is_some_and(|a| a.sample_rate == RATE && a.channels == clean.channels && a.bits_per_sample == Some(32) && a.codec == "PCM float")
        || audio.info().duration.to_units_floor(i64::from(RATE)) != clean.frames as i64
    {
        return Err("Cleanup output must be a 48 kHz, 32-bit WAV with the original channel count and exact sample count; the original audio was kept.".into());
    }
    Ok(())
}

fn process(s: &mut Session, params: &Value) -> Result<Value> {
    #[cfg(target_arch = "wasm32")]
    { let _ = (s, params); Err(bad("audioCleanup.process", "local speech cleanup requires the desktop application")) }
    #[cfg(not(target_arch = "wasm32"))]
    { native::process(s, params) }
}

pub fn commands() -> Vec<CommandSpec> {
    type Run = fn(&mut Session, &Value) -> Result<Value>;
    let spec = |id, label, params, run: Run, journal| CommandSpec { id, label, menu: &[], shortcut: None, params, enabled: always, run, journal };
    vec![
        spec("audioCleanup.inspect", "Inspect Speech Cleanup", r#"{"clips":[id]?}"#, inspect, false),
        spec("audioCleanup.process", "Clean Source Audio", r#"{"clips":[id]?,"backend":"deepfilternet|resemble-denoise|resemble-enhance"?}"#, process, true),
        spec("audioCleanup.apply", "Apply Speech Cleanup", r#"{"job":id}"#, apply, true),
        spec("audioCleanup.restore", "Restore Original Audio", r#"{"clips":[id]?}"#, restore, true),
    ]
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct SourcePlan {
        item: ItemId,
        path: String,
        key: String,
        channels: u32,
        frames: u64,
        stamp: (u64, Option<SystemTime>),
    }

    pub(super) fn source_stamp(path: &str) -> std::result::Result<(u64, Option<SystemTime>), String> {
        let metadata = fs::metadata(path).map_err(|e| format!("Cannot read original file {path}: {e}"))?;
        if !metadata.is_file() { return Err(format!("Original is not a regular file: {path}")); }
        Ok((metadata.len(), metadata.modified().ok()))
    }

    pub(super) fn process(s: &mut Session, params: &Value) -> Result<Value> {
        let command = "audioCleanup.process";
        selection_params(params, command)?;
        if params.get("backend").is_some_and(|backend| backend.as_str().is_none()) { return Err(bad(command, "backend must be a string")); }
        let backend = str_p(params, "backend").unwrap_or(&s.prefs.media_analysis.cleanup_backend).to_string();
        if !backend_ok(&backend) { return Err(bad(command, "unknown cleanup backend")); }
        let dir = tools_dir(s);
        if !tools_ready(&dir, &backend) {
            return Err(bad(command, format!("Local cleanup tools are not prepared in {}. Run packaging/audio-cleanup/prepare.sh for the chosen backend, then set Media Analysis → Cleanup Tools Folder if you used another location.", dir.display())));
        }
        if s.audio_cleanup_jobs.len() >= 128 { return Err(bad(command, "cleanup job limit reached; save the project and restart FilmCraft")); }
        if s.audio_cleanup_jobs.iter().any(|pending| s.jobs.iter().any(|j| j.id == pending.job && !j.progress.finished.load(Ordering::Relaxed))) {
            return Err(bad(command, "another cleanup job is running; wait for it or cancel it first"));
        }
        let items = selected(s, params);
        if items.is_empty() || items.len() > 32 { return Err(bad(command, "select audio clips from 1–32 media files")); }
        if let Some(sequence) = s.active_sequence() {
            if crate::essential_sound::targets(s, params).iter().filter_map(|clip| sequence.find_item(*clip))
                .any(|(_, clip)| s.project.resolve_media(clip.item).is_none())
            {
                return Err(bad(command, "select imported media clips inside the nested sequence; cleanup cannot replace an entire nested mix"));
            }
        }
        unlocked(&s.project, &items, command)?;
        let mut plans = Vec::new();
        let mut total_bytes = 0u64;
        for id in &items {
            let (_, media, _) = s.project.resolve_media(*id).ok_or_else(|| bad(command, "media no longer exists"))?;
            let MediaRef::File { path } = &media.media else { return Err(bad(command, "cleanup requires an imported audio/video file")); };
            if media.offline { return Err(bad(command, "relink offline originals before cleaning audio")); }
            if media.info.audio_streams.len() != 1 { return Err(bad(command, "cleanup currently supports files with one audio stream (mono or multichannel)")); }
            let audio = media.info.audio().ok_or_else(|| bad(command, "source has no audio"))?;
            let frames = u64::try_from(media.info.duration.to_units_floor(i64::from(RATE))).map_err(|_| bad(command, "invalid source duration"))?;
            let bytes = frames.checked_mul(u64::from(audio.channels)).and_then(|n| n.checked_mul(4)).ok_or_else(|| bad(command, "audio is too large"))?;
            if !(1..=8).contains(&audio.channels) || frames == 0 || frames > MAX_FRAMES || bytes > MAX_WAV_BYTES {
                return Err(bad(command, "cleanup supports 1–8 channels, up to 6 hours and 2 GiB of uncompressed audio per source"));
            }
            total_bytes = total_bytes.checked_add(bytes).ok_or_else(|| bad(command, "audio batch is too large"))?;
            if total_bytes > 2 * MAX_WAV_BYTES { return Err(bad(command, "select fewer source files; this batch exceeds 4 GiB of uncompressed audio")); }
            plans.push(SourcePlan { item: *id, path: path.clone(), key: cleanup_source_key(media), channels: audio.channels, frames,
                stamp: source_stamp(path).map_err(|e| bad(command, e))? });
        }
        let id = s.jobs.iter().map(|j| j.id).max().unwrap_or(0).checked_add(1).ok_or_else(|| bad(command, "job ID limit reached"))?;
        let job = Job { id, label: format!("Speech Cleanup · {backend}"), progress: Arc::default(), result: Arc::default() };
        job.progress.total.store((plans.len() as u64) * 3, Ordering::Relaxed);
        let outputs = Arc::new(Mutex::new(None));
        let pending = PendingCleanup { job: id, backend: backend.clone(), applied: false, snapshot: s.project.clone(), outputs: outputs.clone(),
            source_stamps: plans.iter().map(|p| (p.item, p.stamp)).collect(), items: items.clone(), superseded_items: BTreeSet::new() };
        let base = PathBuf::from(crate::voiceover::media_dir(s, &Value::Null, "Cleaned Audio")).join("FilmCraft Cleaned Audio");
        let (pool, services) = (s.media.clone(), s.services.clone());
        let worker = job.clone();
        let run = crate::export_tools::guard_job(job.progress.clone(), job.result.clone(), move || {
            let start = Instant::now();
            let outcome = run_batch(&plans, &backend, &dir, &base, &pool, &*services, &worker.progress).map(|cleaned| {
                let paths: Vec<String> = cleaned.iter().map(|(_, c)| c.path.clone()).collect();
                *outputs.lock().unwrap_or_else(|e| e.into_inner()) = Some(cleaned);
                filmcraft_export::Report { path: paths.first().cloned().unwrap_or_default(), frames: plans.iter().map(|p| p.frames).sum(),
                    seconds: start.elapsed().as_secs_f64(), bytes: total_bytes, render_fps: 0.0, extra_files: paths.into_iter().skip(1).collect() }
            });
            if let Err(error) = &outcome { *worker.progress.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.clone()); }
            status(&worker.progress, if outcome.is_ok() { "Ready — apply cleaned audio" } else { "Cleanup failed; original audio kept" });
            *worker.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
            worker.progress.finished.store(true, Ordering::Release);
        });
        std::thread::Builder::new().name("filmcraft-audio-cleanup".into()).spawn(run).map_err(|e| bad(command, format!("Cannot start cleanup: {e}")))?;
        s.jobs.push(job);
        s.audio_cleanup_jobs.push(pending);
        Ok(json!({"job": id, "items": items.iter().map(|i| i.0).collect::<Vec<_>>()}))
    }

    fn status(progress: &filmcraft_export::Progress, message: &str) {
        *progress.status.lock().unwrap_or_else(|e| e.into_inner()) = message.into();
    }

    fn cancelled(progress: &filmcraft_export::Progress) -> std::result::Result<(), String> {
        if progress.cancel.load(Ordering::Relaxed) { Err("Speech cleanup cancelled; original audio kept".into()) } else { Ok(()) }
    }

    struct WorkingDirectory { path: PathBuf, keep: bool }
    impl Drop for WorkingDirectory {
        fn drop(&mut self) {
            if !self.keep { let _ = fs::remove_dir_all(&self.path); }
        }
    }

    fn working_directory(base: &Path) -> std::result::Result<WorkingDirectory, String> {
        fs::create_dir_all(base).map_err(|e| format!("Cannot create cleaned-audio directory: {e}"))?;
        let base = fs::canonicalize(base).map_err(|e| format!("Cannot resolve cleaned-audio directory: {e}"))?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos();
        for attempt in 0..100u32 {
            let path = base.join(format!("cleanup-{stamp}-{}-{attempt}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(WorkingDirectory { path, keep: false }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Cannot create cleanup working directory: {e}")),
            }
        }
        Err("Cannot reserve a unique cleanup directory".into())
    }

    fn run_batch(plans: &[SourcePlan], backend: &str, tools: &Path, base: &Path, pool: &crate::media_pool::MediaPool,
        services: &dyn crate::Services, progress: &filmcraft_export::Progress) -> std::result::Result<Outputs, String>
    {
        let mut directory = working_directory(base)?;
        let mut outputs = Vec::new();
        for plan in plans {
            cancelled(progress)?;
            status(progress, "Reading original audio…");
            if source_stamp(&plan.path)? != plan.stamp { return Err("Original file changed on disk; run cleanup again".into()); }
            let original = pool.open_file(&plan.path, services).map_err(|e| format!("Cannot read original {}: {e}", plan.path))?;
            if original.info().audio_streams.len() != 1 || original.info().duration.to_units_floor(i64::from(RATE)) != plan.frames as i64 {
                return Err("Original file audio or duration changed since import; reimport the source before cleaning it".into());
            }
            let input = directory.path.join(format!("input-{}.wav", plan.item.0));
            let output = directory.path.join(format!("cleaned-{}.wav", plan.item.0));
            write_input(&*original, plan, &input, progress)?;
            progress.done.fetch_add(1, Ordering::Relaxed);
            status(progress, &format!("Cleaning speech with {backend}…"));
            run_tool(tools, backend, &input, &output, progress)?;
            progress.done.fetch_add(1, Ordering::Relaxed);
            cancelled(progress)?;
            let clean = AudioCleanup { path: output.to_string_lossy().into_owned(), backend: backend.into(), source_key: plan.key.clone(),
                frames: plan.frames, channels: plan.channels, sample_rate: RATE };
            validate_output(pool, services, &clean)?;
            if source_stamp(&plan.path)? != plan.stamp { return Err("Original file changed on disk while cleanup ran; run cleanup again".into()); }
            fs::remove_file(&input).map_err(|e| format!("Cannot remove temporary cleanup audio: {e}"))?;
            outputs.push((plan.item, clean));
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
        cancelled(progress)?;
        directory.keep = true;
        Ok(outputs)
    }

    fn write_input(source: &dyn filmcraft_media::MediaSource, plan: &SourcePlan, path: &Path,
        progress: &filmcraft_export::Progress) -> std::result::Result<(), String>
    {
        let bytes = plan.frames.checked_mul(u64::from(plan.channels)).and_then(|n| n.checked_mul(4))
            .filter(|n| *n <= MAX_WAV_BYTES).ok_or_else(|| "Cleanup input is too large".to_string())?;
        let data_len = u32::try_from(bytes).map_err(|e| e.to_string())?;
        let mut file = OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| format!("Cannot create cleanup input: {e}"))?;
        let io = |e: std::io::Error| format!("Cannot write cleanup input: {e}");
        // IEEE-float RIFF WAV: adapter consumes this exact source clock and channel count.
        file.write_all(b"RIFF").map_err(io)?;
        file.write_all(&(data_len + 36).to_le_bytes()).map_err(io)?;
        file.write_all(b"WAVEfmt \x10\0\0\0\x03\0").map_err(io)?;
        file.write_all(&(plan.channels as u16).to_le_bytes()).map_err(io)?;
        file.write_all(&RATE.to_le_bytes()).map_err(io)?;
        file.write_all(&(RATE * plan.channels * 4).to_le_bytes()).map_err(io)?;
        file.write_all(&((plan.channels * 4) as u16).to_le_bytes()).map_err(io)?;
        file.write_all(&32u16.to_le_bytes()).map_err(io)?;
        file.write_all(b"data").map_err(io)?;
        file.write_all(&data_len.to_le_bytes()).map_err(io)?;
        let mut at = 0u64;
        while at < plan.frames {
            cancelled(progress)?;
            let count = (plan.frames - at).min(8192) as usize;
            let buffer = source.audio(at as i64, count, RATE).map_err(|e| format!("Cannot decode original audio: {e}"))?;
            if buffer.sample_rate != RATE || buffer.channels.len() != plan.channels as usize || buffer.channels.iter().any(|c| c.len() != count) {
                return Err("Original audio decoder returned an unexpected channel count or sample count".into());
            }
            let mut interleaved = Vec::with_capacity(count * plan.channels as usize * 4);
            for frame in 0..count {
                for channel in &buffer.channels {
                    let sample = channel[frame]; // all channel lengths were checked above
                    if !sample.is_finite() { return Err("Original audio contains non-finite samples".into()); }
                    interleaved.extend_from_slice(&sample.to_le_bytes());
                }
            }
            file.write_all(&interleaved).map_err(io)?;
            at += count as u64;
        }
        file.sync_all().map_err(io)
    }

    // Kill and reap the child on cancellation, timeout, I/O failure and worker panic.
    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
    }

    fn run_tool(tools: &Path, backend: &str, input: &Path, output: &Path, progress: &filmcraft_export::Progress) -> std::result::Result<(), String> {
        let log_path = output.with_extension("log");
        let log = File::create(&log_path).map_err(|e| format!("Cannot create cleanup log: {e}"))?;
        let child = Command::new(tools.join("run-cleanup"))
            .arg("--backend").arg(backend).arg("--input").arg(input).arg("--output").arg(output)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(log))
            .spawn().map_err(|e| format!("Cannot launch local speech cleanup: {e}. Run packaging/audio-cleanup/prepare.sh first."))?;
        let mut child = ChildGuard(child);
        let start = Instant::now();
        loop {
            cancelled(progress)?;
            if start.elapsed() > Duration::from_secs(6 * 3600) { return Err("Speech cleanup exceeded its six-hour time limit".into()); }
            if fs::metadata(&log_path).map_err(|e| e.to_string())?.len() > 4 * 1024 * 1024 { return Err("Speech cleanup stopped after excessive diagnostic output; see the tool installation".into()); }
            if let Some(exit) = child.0.try_wait().map_err(|e| format!("Cannot read cleanup process status: {e}"))? {
                if exit.success() { let _ = fs::remove_file(&log_path); return Ok(()); }
                let mut file = File::open(&log_path).map_err(|e| e.to_string())?;
                let len = file.metadata().map_err(|e| e.to_string())?.len();
                file.seek(SeekFrom::Start(len.saturating_sub(8192))).map_err(|e| e.to_string())?;
                let mut tail = Vec::new();
                file.take(8192).read_to_end(&mut tail).map_err(|e| e.to_string())?;
                return Err(format!("{backend} failed ({exit}): {}", String::from_utf8_lossy(&tail).trim()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
