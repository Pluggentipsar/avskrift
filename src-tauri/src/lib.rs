//! Tauri command surface for Avskrift: download/list models, transcribe (+diarise), anonymise the
//! transcript, and export. Heavy work runs on a blocking thread pool via `tauri::async_runtime`.

mod aec;
mod meeting;
mod ai;
mod align;
mod audio;
mod capture;
mod diarize;
mod dictation;
#[cfg(windows)]
mod dictation_native;
mod docio;
mod download;
mod engine;
mod jobs;
mod llm;
mod memory;
mod models;
mod model_files;
mod markdown_docx;
mod pianissimo;
mod pii;
mod summarize;
mod templates;
mod grounded;
mod text_budget;
mod storage;
mod work;
mod transcribe;
mod textklipp;
mod transcript;
mod updates;
mod wordalign;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engine::{AnalyzeResult, Engine, ModelPaths as PiiPaths};
use models::{ModelPaths, SummaryModelInfo, WhisperModelInfo};
use pii::Category;
use summarize::Summarizer;
use tauri::{AppHandle, Emitter, Manager, State};
use transcribe::Transcriber;
use transcript::Transcript;

/// A running meeting's live worker: the join handle (returns the utterances it transcribed) paired
/// with an abort flag. Setting the flag makes the worker stop draining its backlog promptly at stop,
/// so finalisation can fall back to a single batch pass instead of a slow per-chunk catch-up.
type MeetingWorker = (std::thread::JoinHandle<meeting::LiveResult>, Arc<AtomicBool>);

/// All long-lived backend state, managed by Tauri.
struct Backend {
    engine: Engine,
    /// The most recent transcript (timings + speakers), held for export.
    transcript: Mutex<Option<Transcript>>,
    /// Lazily-loaded summariser, keyed by the loaded model id (reloaded on change).
    summarizer: Mutex<Option<(String, Summarizer)>>,
    /// The live meeting recording (dual WASAPI streams), while one is in progress.
    meeting: Mutex<Option<capture::MeetingCapture>>,
    /// Background worker that transcribes meeting chunks live; joined on stop. It RETURNS the
    /// utterances it accumulated (rather than writing shared state), so finalisation can run detached
    /// while a brand-new meeting starts without the two racing over a shared buffer.
    meeting_worker: Mutex<Option<MeetingWorker>>,
    paths: ModelPaths,
}

fn emit(app: &AppHandle, msg: impl Into<String>) {
    let _ = app.emit("avskrift:progress", msg.into());
}

#[tauri::command]
fn begin_work() -> Result<String, String> { work::begin().map_err(|e| e.to_string()) }
#[tauri::command]
fn cancel_work(id: String) -> bool { work::cancel(&id) }
#[tauri::command]
fn forget_work(id: String) { work::forget(&id); }

#[tauri::command]
fn meeting_levels() -> Vec<capture::ChannelLevel> { capture::levels() }
#[tauri::command]
async fn test_meeting_audio(app:AppHandle, mic_device:Option<String>, system_device:Option<String>) -> Result<Vec<capture::ChannelLevel>,String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<dictation::Dictation>().while_idle(|| {
            let backend=app.state::<Backend>();
            let slot=backend.meeting.lock().unwrap();
            if slot.is_some() { return Err("Avsluta inspelningen innan du testar ljudet.".into()); }
            let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            let mic=std::env::temp_dir().join(format!("avskrift-test-{stamp}-mic.wav"));
            let sys=std::env::temp_dir().join(format!("avskrift-test-{stamp}-system.wav"));
            let result=(|| {
                let (cap,rx)=capture::MeetingCapture::start(mic.clone(),sys.clone(),mic_device,system_device)?;
                drop(rx);
                let mut maximum=capture::levels();
                for _ in 0..30 {
                    std::thread::sleep(Duration::from_millis(100));
                    for (max,now) in maximum.iter_mut().zip(capture::levels()) {
                        max.name=now.name;max.peak=max.peak.max(now.peak);max.active=now.active;
                    }
                }
                let files=cap.stop()?;if let Some(e)=files.capture_error{return Err(e);}Ok(maximum)
            })();
            let _=std::fs::remove_file(mic);let _=std::fs::remove_file(sys);
            result
        })
    }).await.map_err(|e|e.to_string())?
}
#[tauri::command]
async fn organize_job(app: AppHandle, id:String, pinned:Option<bool>, archived:Option<bool>, last_opened:Option<String>) -> Result<(),String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend=app.state::<Backend>();
        jobs::edit(&backend.paths.jobs_dir,&id,|job| {
            if let Some(v)=last_opened {job.extra.insert("lastOpened".into(),v.into());}
            if let Some(v)=pinned {job.extra.insert("pinned".into(),v.into());}
            if let Some(v)=archived {job.extra.insert("archived".into(),v.into());}
            Ok(())
        }).map(|_|()).map_err(|e|e.to_string())
    }).await.map_err(|e|e.to_string())?
}
#[tauri::command]
async fn meeting_devices() -> Result<Vec<capture::InputDevice>,String> {
    tauri::async_runtime::spawn_blocking(capture::devices).await.map_err(|e|e.to_string())?
}

// ---- Models ----
#[derive(serde::Serialize)]
#[serde(rename_all="camelCase")]
struct RuntimeMemoryStatus {
    busy: bool,
    memory: Option<memory::MemoryInfo>,
    text: Option<String>,
    speech: Option<String>,
}
#[tauri::command]
async fn runtime_memory_status() -> Result<RuntimeMemoryStatus,String> {
    tauri::async_runtime::spawn_blocking(|| {
        let Ok(_work)=memory::WORK.try_lock() else {
            return RuntimeMemoryStatus{busy:true,memory:None,text:None,speech:None};
        };
        RuntimeMemoryStatus{busy:false,memory:Some(memory::sample()),text:llm::cache_status(),speech:pianissimo::cache_status().or_else(transcribe::cache_status)}
    }).await.map_err(|e|e.to_string())
}

fn start_model_maintenance(app:AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(15));
        // Never wait for, interrupt or release an active native model.
        if let Ok(_work)=memory::WORK.try_lock() {
            let pressure=memory::sample().pressure();
            let now=std::time::Instant::now();
            llm::sweep(now,pressure);
            transcribe::sweep(now,pressure);
            pianissimo::sweep(now,pressure);
            wordalign::sweep(now,pressure);
            app.state::<Backend>().engine.sweep(now,pressure);
        }
    });
}


#[tauri::command]
fn list_whisper_models(backend: State<Backend>) -> Vec<WhisperModelInfo> {
    backend.paths.whisper_catalogue()
}

/// Download a Whisper model by id into the writable model dir, emitting `avskrift:download`
/// progress events with `{ id, downloaded, total }`.
#[tauri::command]
async fn download_whisper_model(app: AppHandle, id: String) -> Result<(), String> {
    if id == avskrift_pianissimo::ID {
        return tauri::async_runtime::spawn_blocking(move || {
            let dir=app.state::<Backend>().paths.pianissimo_dir.clone();
            pianissimo::install(&dir,&|message| {
                let _=app.emit("avskrift:model-stage",serde_json::json!({"id":id,"message":message}));
            },&|downloaded,total| {
                let _=app.emit("avskrift:download",serde_json::json!({"id":id,"downloaded":downloaded,"total":total}));
            }).map_err(|e|e.to_string())
        }).await.map_err(|e|e.to_string())?;
    }

    let (url, dest) = {
        let backend = app.state::<Backend>();
        let url = models::whisper_url(&id).ok_or_else(|| format!("okänd modell: {id}"))?.to_string();
        (url, backend.paths.speech_file(&id))
    };

    let app_for_cb = app.clone();
    let id_cb = id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        download::to_file(&url, &dest, &|downloaded, total| {
            let _ = app_for_cb.emit(
                "avskrift:download",
                serde_json::json!({ "id": id_cb, "downloaded": downloaded, "total": total }),
            );
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

// ---- Manual model install (when downloads are blocked) ----

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelLink {
    url: String,
    file: String,
}

/// The files a model needs, to download in a browser when the app cannot reach the server.
#[tauri::command]
fn model_download_links(backend: State<Backend>, kind: String, id: String) -> Result<Vec<ModelLink>, String> {
    let sources = model_files::sources(&backend.paths, &kind, &id).map_err(|e| e.to_string())?;
    Ok(sources.iter().map(|s| ModelLink { url: s.url.clone(), file: model_files::file_name(&s.url).to_string() }).collect())
}

/// Put files downloaded in a browser in place (checked like a download). Returns URLs still missing.
#[tauri::command]
async fn import_model_files(app: AppHandle, kind: String, id: String, paths: Vec<String>) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        let picked: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
        model_files::import(&backend.paths, &kind, &id, &picked)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

// ---- Exact word times (Textklipp) ----

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct WordAlignStatus {
    /// Model files are installed.
    ready: bool,
    /// A download source is configured in this build.
    available: bool,
    size_mb: u32,
}

#[tauri::command]
fn wordalign_status(backend: State<Backend>) -> WordAlignStatus {
    WordAlignStatus {
        ready: wordalign::ready(&backend.paths.wordalign_dir),
        available: wordalign::SOURCE.is_some(),
        size_mb: avskrift_wordalign::SIZE_MB,
    }
}

/// Download and verify the word-alignment model, emitting `avskrift:download` with id "wordalign".
#[tauri::command]
async fn download_wordalign_model(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = app.state::<Backend>().paths.wordalign_dir.clone();
        wordalign::install(
            &dir,
            &|message| {
                let _ = app.emit("avskrift:model-stage", serde_json::json!({"id": "wordalign", "message": message}));
            },
            &|downloaded, total| {
                let _ = app.emit(
                    "avskrift:download",
                    serde_json::json!({"id": "wordalign", "downloaded": downloaded, "total": total}),
                );
            },
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---- Textklipp: video projects ----

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TextklippProbe {
    media: avskrift_textklipp::MediaInfo,
    /// Extra disk the project needs next to the original (audio + proxy).
    working_bytes: u64,
}

#[tauri::command]
async fn textklipp_probe(app: AppHandle, path: String) -> Result<TextklippProbe, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let media = textklipp::probe(&app.state::<Backend>().paths.ffmpeg_tools(), Path::new(&path))?;
        Ok::<_, anyhow::Error>(TextklippProbe { working_bytes: media.working_bytes(), media })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

fn emit_percent(app: &AppHandle) -> textklipp::Pct {
    let app = app.clone();
    std::sync::Arc::new(move |p: i32| {
        let _ = app.emit("avskrift:percent", p);
    })
}

#[tauri::command]
async fn textklipp_import(app: AppHandle, args: textklipp::ImportArgs, work_id: Option<String>) -> Result<textklipp::Project, String> {
    tauri::async_runtime::spawn_blocking(move || {
        work::run(work_id, || {
            let paths = &app.state::<Backend>().paths;
            textklipp::import(paths, &args, &|m| emit(&app, m), &emit_percent(&app))
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn textklipp_export(app: AppHandle, id: String, args: textklipp::ExportArgs, work_id: Option<String>) -> Result<textklipp::ExportResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        work::run(work_id, || {
            let paths = &app.state::<Backend>().paths;
            let pct = emit_percent(&app);
            textklipp::export(paths, &id, &args, &|m| emit(&app, m), &*pct)
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn textklipp_make_proxy(app: AppHandle, id: String, work_id: Option<String>) -> Result<textklipp::Project, String> {
    tauri::async_runtime::spawn_blocking(move || {
        work::run(work_id, || {
            let paths = &app.state::<Backend>().paths;
            let mut p = textklipp::load(&paths.textklipp_dir, &id)?;
            let pct = emit_percent(&app);
            textklipp::build_proxy(paths, &mut p, &|m| emit(&app, m), &*pct)?;
            Ok(p)
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}
#[tauri::command]
fn textklipp_list(backend: State<Backend>) -> Vec<textklipp::ProjectMeta> {
    textklipp::list(&backend.paths.textklipp_dir)
}

#[tauri::command]
fn textklipp_open(backend: State<Backend>, id: String) -> Result<textklipp::Project, String> {
    textklipp::load(&backend.paths.textklipp_dir, &id).map_err(|e| e.to_string())
}

#[tauri::command]
fn textklipp_save_edits(backend: State<Backend>, id: String, edits: avskrift_textklipp::EditList) -> Result<String, String> {
    let root = &backend.paths.textklipp_dir;
    let mut p = textklipp::load(root, &id).map_err(|e| e.to_string())?;
    p.edits = edits;
    p.updated_at = textklipp::now();
    textklipp::save(root, &p).map_err(|e| e.to_string())?;
    Ok(p.updated_at)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TextklippMedia {
    /// Playable file: the proxy for video, else the extracted audio.
    playback: Option<String>,
    is_video: bool,
}

#[tauri::command]
fn textklipp_media(backend: State<Backend>, id: String) -> Result<TextklippMedia, String> {
    let root = &backend.paths.textklipp_dir;
    let p = textklipp::load(root, &id).map_err(|e| e.to_string())?;
    let dir = textklipp::project_dir(root, &id).map_err(|e| e.to_string())?;
    let file = match &p.proxy {
        Some(proxy) => Some(dir.join(proxy)),
        None if p.media.video.is_none() => Some(dir.join(textklipp::AUDIO_FILE)),
        None => None,
    };
    Ok(TextklippMedia {
        playback: file.filter(|f| f.is_file()).map(|f| f.to_string_lossy().into_owned()),
        is_video: p.proxy.is_some(),
    })
}

#[tauri::command]
async fn textklipp_waveform(app: AppHandle, id: String, start: f64, end: f64, bars: usize) -> Result<Vec<f32>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        textklipp::waveform(&app.state::<Backend>().paths.textklipp_dir, &id, start, end, bars)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn textklipp_silences(app: AppHandle, id: String, min: f64) -> Result<Vec<(f64, f64)>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        textklipp::silences(&app.state::<Backend>().paths.textklipp_dir, &id, min)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn textklipp_preview(app: AppHandle, id: String, edits: avskrift_textklipp::EditList) -> Result<textklipp::Preview, String> {
    tauri::async_runtime::spawn_blocking(move || {
        textklipp::preview(&app.state::<Backend>().paths.textklipp_dir, &id, &edits)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn textklipp_delete(backend: State<Backend>, id: String) -> Result<(), String> {
    textklipp::delete(&backend.paths.textklipp_dir, &id).map_err(|e| e.to_string())
}

// ---- Summarisation models & templates ----

#[tauri::command]
fn list_summary_models(backend: State<Backend>) -> Vec<SummaryModelInfo> {
    backend.paths.summary_catalogue()
}

#[derive(serde::Serialize)]
struct TemplateInfo {
    id: String,
    label: String,
}

#[tauri::command]
fn list_summary_templates() -> Vec<TemplateInfo> {
    summarize::TEMPLATES.iter().map(|t| TemplateInfo { id: t.id.to_string(), label: t.label.to_string() }).collect()
}

/// Download a summary model (GGUF + tokenizer) by id, emitting `avskrift:download` progress.
#[tauri::command]
async fn download_summary_model(app: AppHandle, id: String) -> Result<(), String> {
    let (gguf_url, tok_url, gguf_dest, tok_dest) = {
        let backend = app.state::<Backend>();
        let (gguf_url, tok_url) = models::summary_urls(&id).ok_or_else(|| format!("okänd modell: {id}"))?;
        let (gguf_dest, tok_dest) = backend.paths.summary_files(&id);
        (gguf_url.to_string(), tok_url.to_string(), gguf_dest, tok_dest)
    };

    let app_cb = app.clone();
    let id_cb = id.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        // Tokenizer first (small), then the large GGUF with progress.
        download::to_file(&tok_url, &tok_dest, &|_, _| {}).map_err(|e| e.to_string())?;
        download::to_file(&gguf_url, &gguf_dest, &|downloaded, total| {
            let _ = app_cb.emit(
                "avskrift:download",
                serde_json::json!({ "id": id_cb, "downloaded": downloaded, "total": total }),
            );
        })
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SummarizeArgs {
    /// Transcript text to summarise (utterances joined; may be the anonymised version).
    text: String,
    model: String,
    /// Built-in template id, or "custom" to use `custom_headings`.
    template: String,
    /// User's own agenda/headings, used when `template == "custom"`.
    #[serde(default)]
    custom_headings: String,
}

/// Generate structured Swedish minutes from a transcript. Returns the draft markdown — always shown
/// to the user as an editable draft with an "AI-generated, review" warning.
#[tauri::command]
async fn summarize(app: AppHandle, args: SummarizeArgs, work_id: Option<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || run_summarize(&app, args)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn run_summarize(app: &AppHandle, args: SummarizeArgs) -> anyhow::Result<String> {
    let backend = app.state::<Backend>();
    let progress = |m: &str| emit(app, m);

    let (gguf, tok) = backend.paths.summary_files(&args.model);
    if !gguf.exists() || !tok.exists() {
        return Err(anyhow::anyhow!("Sammanfattningsmodellen '{}' är inte nedladdad. Hämta den först.", args.model));
    }

    // Lazily (re)load the summariser when the selected model changes.
    let mut guard = backend.summarizer.lock().unwrap();
    let needs_load = !matches!(&*guard, Some((cur, _)) if *cur == args.model);
    if needs_load {
        progress(&format!("Laddar modell ({})…", args.model));
        *guard = None; // Free the previous model before allocating the replacement (RAM/VRAM).
        *guard = Some((args.model.clone(), Summarizer::load(&gguf, &tok)?));
    }
    // Resolve the structure instruction: built-in template, or the user's own agenda.
    let structure: String = if args.template == "custom" {
        if args.custom_headings.trim().is_empty() {
            return Err(anyhow::anyhow!("ingen egen mall angiven"));
        }
        summarize::custom_structure(&args.custom_headings)
    } else {
        summarize::template(&args.template)
            .ok_or_else(|| anyhow::anyhow!("okänd mall: {}", args.template))?
            .structure
            .to_string()
    };

    let (_, summarizer) = guard.as_ref().unwrap();
    summarizer.summarize(&args.text, &structure, &progress)
}

// ---- Transcription ----
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DraftArgs {
    model: String,
    instructions: String,
    #[serde(default)]
    sources: Vec<grounded::Source>,
    #[serde(default)]
    text: String,
}

fn with_draft_model<T>(app: &AppHandle, model: &str, run: impl FnOnce(&Summarizer) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let backend = app.state::<Backend>();
    let (gguf,tok)=backend.paths.summary_files(model);
    if !gguf.exists() || !tok.exists() { anyhow::bail!("Hämta den valda textmodellen först, under Modeller på datorn."); }
    let mut guard=backend.summarizer.lock().unwrap();
    if !matches!(&*guard,Some((id,_)) if id==model) {
        emit(app,"Laddar textmodellen…"); *guard=None;
        *guard=Some((model.to_string(),Summarizer::load(&gguf,&tok)?));
    }
    run(&guard.as_ref().unwrap().1)
}

#[tauri::command]
async fn create_grounded_draft(app: AppHandle, args: DraftArgs, work_id: Option<String>) -> Result<grounded::Draft,String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || {
        with_draft_model(&app,&args.model,|model| model.grounded(&args.sources,&args.instructions,&|m|emit(&app,m)))
    })).await.map_err(|e|e.to_string())?.map_err(|e|e.to_string())
}

#[tauri::command]
async fn rewrite_dictation(app: AppHandle, args: DraftArgs, work_id: Option<String>) -> Result<String,String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || with_draft_model(&app,&args.model,|model|model.rewrite(&args.text,&args.instructions))))
        .await.map_err(|e|e.to_string())?.map_err(|e|e.to_string())
}

#[derive(serde::Deserialize)]
#[serde(rename_all="camelCase")]
struct TemplateArgs { template: templates::Template, sources: Vec<grounded::Source>, model: String }
#[tauri::command]
async fn create_template_draft(app: AppHandle, args: TemplateArgs, work_id: Option<String>) -> Result<Vec<templates::Value>,String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || {
        templates::validate(&args.template)?;
        with_draft_model(&app,&args.model,|model|model.from_template(&args.template,&args.sources,&|m|emit(&app,m)))
    })).await.map_err(|e|e.to_string())?.map_err(|e|e.to_string())
}
#[tauri::command]
fn template_package(template: templates::Template, sources: Vec<grounded::Source>, source_label: String) -> Result<String,String> {
    templates::package(&template,&sources,&source_label).map_err(|e|e.to_string())
}
fn template_bank(backend: &Backend) -> PathBuf { backend.paths.jobs_dir.parent().unwrap_or(&backend.paths.jobs_dir).join("document-templates-v1.json") }
#[tauri::command]
fn list_document_templates(backend: State<Backend>) -> Result<Vec<templates::Template>,String> { templates::list(&template_bank(&backend)).map_err(|e|e.to_string()) }
#[tauri::command]
fn save_document_template(backend: State<Backend>, template: templates::Template, expected: Option<u32>) -> Result<templates::Template,String> { templates::save(&template_bank(&backend),template,expected).map_err(|e|e.to_string()) }
#[tauri::command]
fn import_document_template(path: String) -> Result<templates::Template,String> { templates::read_import(Path::new(&path)).map_err(|e|e.to_string()) }
#[tauri::command]
fn export_document_template(path: String, template: templates::Template) -> Result<(),String> {
    (||->anyhow::Result<()>{templates::validate(&template)?;storage::atomic_write(Path::new(&path),&serde_json::to_vec_pretty(&template)?)})().map_err(|e|e.to_string())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscribeArgs {
    path: String,
    model: String,
    /// ISO code or "auto".
    language: String,
    diarize: bool,
    /// Force a speaker count, or `None` to let clustering decide.
    num_speakers: Option<usize>,
    /// Capture word-level timestamps (slightly slower).
    #[serde(default)]
    word_timestamps: bool,
    /// Translate speech to English instead of transcribing verbatim.
    #[serde(default)]
    translate: bool,
}

#[tauri::command]
async fn transcribe(app: AppHandle, args: TranscribeArgs, work_id: Option<String>) -> Result<Transcript, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || run_transcription(&app, args)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn run_transcription(app: &AppHandle, args: TranscribeArgs) -> anyhow::Result<Transcript> {
    let backend = app.state::<Backend>();
    let progress = |m: &str| emit(app, m);

    progress("Läser ljudfil…");
    let audio = audio::load(Path::new(&args.path))?;

    let model_path = backend.paths.speech_file(&args.model);
    let app_pct = app.clone();
    let raw = {
        let mut tr = Transcriber::new();
        tr.transcribe(
            &args.model,
            &model_path,
            &audio.samples,
            &args.language,
            args.word_timestamps,
            args.translate,
            &progress,
            move |p| {
                let _ = app_pct.emit("avskrift:percent", p);
            },
        )?
    };

    let percent = |p: i32| {
        let _ = app.emit("avskrift:percent", p);
    };
    let mut utterances = if args.diarize {
        let voices = analyze_voices(&backend, Path::new(&args.path), &audio.samples, &progress, &percent)?;
        align::with_speakers(raw, &voices.turns(args.num_speakers)?)
    } else {
        align::without_speakers(raw)
    };

    // Exact word times (Textklipp) when the Swedish alignment model is installed. Whisper's word
    // times are kept if alignment fails; only a cancel stops the transcription.
    let wordalign_dir = &backend.paths.wordalign_dir;
    if args.word_timestamps
        && !args.translate
        && matches!(args.language.as_str(), "sv" | "auto")
        && utterances.iter().any(|u| !u.words.is_empty())
        && wordalign::ready(wordalign_dir)
    {
        let app_pct = app.clone();
        let pct = move |p: i32| {
            let _ = app_pct.emit("avskrift:percent", p);
        };
        match wordalign::refine(wordalign_dir, &audio.samples, &mut utterances, &progress, pct) {
            Ok(r) => eprintln!(
                "AVskrift ordjustering: {}, {} ljudblock, {} pauser",
                r.device,
                r.sounds.len(),
                r.pauses.len()
            ),
            Err(e) => {
                work::check()?;
                progress(&format!("Exakta ordtider kunde inte beräknas ({e}). Whispers ordtider används."));
            }
        }
    }

    let transcript =
        Transcript { utterances, language: if args.model == avskrift_pianissimo::ID { "sv".into() } else { args.language.clone() }, model: args.model.clone(), diarized: args.diarize };
    work::commit(|| *backend.transcript.lock().unwrap() = Some(transcript.clone()))?;
    progress("Klar");
    Ok(transcript)
}

// ---- Meeting capture (dual-stream: mic = "Jag", system loopback = "Mötet") ----

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartMeetingArgs {
    job: jobs::Job,
    #[serde(default)] mic_device: Option<String>,
    #[serde(default)] system_device: Option<String>,
    /// Whisper model id to transcribe live chunks with.
    model: String,
    /// ISO code or "auto".
    language: String,
    /// Transcribe live during the meeting (true) or only after stop (false — gentler on weak CPUs).
    #[serde(default)]
    live: bool,
}

/// Begin recording a digital meeting: the local microphone and the system/render loopback are
/// captured as two separate source streams (see [`capture`]). A background worker transcribes
/// chunks live and emits `avskrift:meeting-utterance` events. Returns once both streams are open;
/// errors if a recording is already running, the model is missing, or an endpoint can't be opened.
///
/// Async + `spawn_blocking`: opening the two WASAPI endpoints blocks until both report ready, and a
/// synchronous command would run that on the WebView2 main thread and freeze the UI while a slow or
/// contended audio device initialises. Off-thread keeps the window responsive during start.
#[tauri::command]
async fn start_meeting(app: AppHandle, args: StartMeetingArgs) -> Result<StopMeetingAck, String> {
    tauri::async_runtime::spawn_blocking(move || run_start_meeting(&app, args)).await.map_err(|e| e.to_string())?
}

fn run_start_meeting(app: &AppHandle, args: StartMeetingArgs) -> Result<StopMeetingAck, String> {
    app.state::<dictation::Dictation>().while_idle(|| run_start_meeting_idle(app, args))
}

fn run_start_meeting_idle(app: &AppHandle, args: StartMeetingArgs) -> Result<StopMeetingAck, String> {
    let backend = app.state::<Backend>();
    let mut slot = backend.meeting.lock().unwrap();
    if slot.is_some() {
        return Err("En mötesinspelning pågår redan.".to_string());
    }
    if args.model == avskrift_pianissimo::ID { pianissimo::validate(&args.language,false).map_err(|e|e.to_string())?; }
    if !backend.paths.speech_ready(&args.model) {
        return Err(format!("Talmodellen '{}' är inte nedladdad. Hämta den först.", args.model));
    }

    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mic_wav = backend.paths.meetings_dir.join(format!("mote-{ts}-mic.wav"));
    let sys_wav = backend.paths.meetings_dir.join(format!("mote-{ts}-system.wav"));

    let mut job = args.job;
    job.transcription_pending = true;
    job.mic_wav_path = Some(mic_wav.to_string_lossy().into_owned());
    job.audio_path = Some(sys_wav.to_string_lossy().into_owned());
    jobs::save_keeping_category(&backend.paths.jobs_dir, job.clone()).map_err(|e|e.to_string())?;
    let (cap, chunks) = capture::MeetingCapture::start(mic_wav, sys_wav, args.mic_device, args.system_device)?;

    if args.live {
        // One worker drains chunks from BOTH streams and transcribes them serially on the shared
        // Transcriber, emitting each utterance live and accumulating it for the final transcript.
        let worker_app = app.clone();
        let abort = Arc::new(AtomicBool::new(false));
        let worker_abort = abort.clone();
        let worker = std::thread::spawn(move || {
            meeting_worker(worker_app, chunks, args.model, args.language, worker_abort)
        });
        *backend.meeting_worker.lock().unwrap() = Some((worker, abort));
    } else {
        // "Efter mötet"-läge: capture only; both WAVs are transcribed on stop. Dropping the chunk
        // receiver makes the capture threads' sends cheap no-ops (no live worker, no GPU load).
        drop(chunks);
        *backend.meeting_worker.lock().unwrap() = None;
    }

    *slot = Some(cap);
    Ok(StopMeetingAck { mic_wav_path: job.mic_wav_path.unwrap(), system_wav_path: job.audio_path.unwrap(), duration_s: 0.0 })
}

/// Transcribe live meeting chunks until the capture channel closes (recording stopped). Each
/// utterance is emitted to the UI live and accumulated into the returned vec, which `stop_meeting`
/// collects via `JoinHandle::join` to finalise — no shared state, so a new meeting can start
/// immediately while this one's finalisation runs in the background.
fn meeting_worker(
    app: AppHandle,
    chunks: capture::ChunkReceiver,
    model: String,
    language: String,
    abort: Arc<AtomicBool>,
) -> meeting::LiveResult {
    let backend = app.state::<Backend>();
    let model_path = backend.paths.speech_file(&model);
    let noop = |_: &str| {};
    let mut warned_lag = false;
    let mut result = meeting::LiveResult::default();

    loop {
        // Stop promptly if finalisation aborted us (lagging badly → it'll batch-transcribe instead).
        if abort.load(Ordering::Relaxed) {
            break;
        }
        // recv_timeout (not blocking recv) so the abort flag is checked even mid-meeting silence.
        let chunk = match chunks.recv_timeout(Duration::from_millis(250)) {
            Ok(c) => c,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // Normal latency is ~one chunk length; >30 s behind means the machine can't keep up live.
        // Warn the UI once so it can suggest a smaller model or the "efter mötet" mode.
        // Measured from when the chunk was cut, so a paused meeting does not look like lag.
        if !warned_lag && chunk.at.elapsed().as_secs_f64() > 30.0 {
            warned_lag = true;
            let _ = app.emit("avskrift:meeting-lag", true);
        }
        let mic = chunk.source == capture::Source::Mic;
        if mic { result.mic_blocks += 1; } else { result.system_blocks += 1; }
        let chunk_end = chunk.start_s + chunk.samples.len() as f64 / chunk.src_rate.max(1) as f64;
        result.done[if mic { 0 } else { 1 }] = chunk_end;
        let mut samples = audio::resample_to_16k(&chunk.samples, chunk.src_rate);
        if mic { meeting::prepare_mic(&mut samples); }
        if samples.is_empty() {
            result.failed = true; result.gaps.push((mic, chunk.start_s, chunk_end)); continue;
        }
        let raw = {
            let mut tr = Transcriber::new();
            match tr.transcribe(&model, &model_path, &samples, &language, false, false, &noop, |_p| {}) {
                Ok(r) => r,
                Err(e) => {
                    result.failed = true;
                    result.gaps.push((mic, chunk.start_s, chunk_end));
                    let _ = app.emit("avskrift:meeting-warning", format!("{} kunde inte transkriberas live: {e}. Ett nytt försök görs efter stopp.", if mic {"Mikrofonljudet"} else {"Mötesljudet"}));
                    continue;
                },
            }
        };
        let label = match chunk.source {
            capture::Source::Mic => "Jag",
            capture::Source::Meeting => "Mötet",
        };
        if raw.is_empty() { result.failed = true; result.gaps.push((mic, chunk.start_s, chunk_end)); }
        if mic { result.mic_text += raw.len(); } else { result.system_text += raw.len(); }
        for utterance in meeting::utterances(raw,samples.len(),label,chunk.start_s) {
            let _=app.emit("avskrift:meeting-utterance",serde_json::json!({"source":label,"start":utterance.start,"end":utterance.end,"text":utterance.text}));
            result.utterances.push(utterance);
        }
    }
    result
}

/// Pause or resume a running job started with `begin_work`.
#[tauri::command]
fn pause_work(id: String, paused: bool) -> bool {
    work::pause(&id, paused)
}

/// Pause or resume the running meeting recording. Paused time is left out of the recording.
#[tauri::command]
fn pause_meeting(backend: State<Backend>, paused: bool) -> Result<(), String> {
    let meeting = backend.meeting.lock().unwrap();
    let cap = meeting.as_ref().ok_or("Ingen mötesinspelning pågår.")?;
    cap.set_paused(paused);
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopMeetingArgs {
    /// Whisper model id to transcribe both streams with (used only in "efter mötet" mode).
    model: String,
    /// ISO code or "auto".
    language: String,
    /// Frontend-generated id correlating this meeting to its saved project; echoed back in the
    /// `avskrift:meeting-done` / `avskrift:meeting-failed` event so the UI knows which one finished.
    token: String,
    /// Split "Mötet" into the individual participants once the text is complete.
    #[serde(default)]
    separate_voices: bool,
    /// How many people besides you were in the meeting (`None` = guess).
    #[serde(default)]
    num_speakers: Option<usize>,
}

/// Returned by `stop_meeting` immediately after the recording is stopped — the source WAV paths +
/// duration, so the frontend can persist a RECOVERABLE (transcription-pending) project right away,
/// before the background transcription finishes. If the app is killed mid-finalisation, the meeting
/// is still in history with its audio and can be re-transcribed.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StopMeetingAck {
    mic_wav_path: String,
    system_wav_path: String,
    duration_s: f64,
}

/// Stop the meeting and finalise it in the BACKGROUND. The capture is stopped synchronously (so the
/// WASAPI endpoints are freed and the UI can immediately start a new meeting) and the source-WAV paths
/// are returned at once; then transcription + echo-cancel + mix run on a detached task that emits
/// `avskrift:meeting-progress` updates and finally `avskrift:meeting-done` with the transcript + paths
/// (or `avskrift:meeting-failed` on error), tagged with `args.token`. The finalised meeting is NOT
/// written into the shared transcript slot — the frontend saves it straight to history, so it never
/// clobbers whatever project the user moved on to while it transcribed.
#[tauri::command]
async fn stop_meeting(app: AppHandle, args: StopMeetingArgs) -> Result<StopMeetingAck, String> {
    // Synchronous + quick: stop both capture streams and take the live worker, under the meeting
    // locks, so a concurrent start_meeting can't interleave. Errors (e.g. no meeting running) surface
    // to the caller immediately.
    let app_stop = app.clone();
    let (worker, files) = tauri::async_runtime::spawn_blocking(move || stop_capture(&app_stop))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    let ack = StopMeetingAck {
        mic_wav_path: files.mic_wav.clone(),
        system_wav_path: files.sys_wav.clone(),
        duration_s: files.duration_s,
    };

    // Detached: the heavy transcription/mix runs to completion on its own blocking task (dropping the
    // handle does not cancel it) and reports via events. The meeting/worker slots are already free, so
    // the user can start the next meeting right away.
    let _ = tauri::async_runtime::spawn_blocking(move || finalize_meeting(&app, worker, files, args));
    Ok(ack)
}

/// Stop both capture streams (freeing the audio endpoints) and take the live worker, all under the
/// meeting locks so a concurrent `start_meeting` can't interleave. Returns the worker (if live) plus
/// the finished source files.
fn stop_capture(app: &AppHandle) -> anyhow::Result<(Option<MeetingWorker>, capture::MeetingFiles)> {
    let backend = app.state::<Backend>();
    // Take the capture slot AND the worker with the `meeting` lock held across both — `run_start_meeting`
    // holds `meeting` across its whole body, so this closes the (tiny) window where a concurrently
    // starting meeting could have its just-spawned worker stolen by this finalisation.
    let mut meeting = backend.meeting.lock().unwrap();
    let cap = meeting.take().ok_or_else(|| anyhow::anyhow!("Ingen mötesinspelning pågår."))?;
    let worker = backend.meeting_worker.lock().unwrap().take();
    drop(meeting);
    emit(app, "Avslutar inspelning…");
    let files = cap.stop().map_err(|e| anyhow::anyhow!(e))?;
    Ok((worker, files))
}

/// Background finalisation: build the speaker-attributed transcript and the playback mix, then emit
/// the result tagged with the meeting's token. Runs detached from any shared backend state.
fn finalize_meeting(
    app: &AppHandle,
    worker: Option<MeetingWorker>,
    files: capture::MeetingFiles,
    args: StopMeetingArgs,
) {
    match build_meeting(app, worker, &files, &args) {
        Ok((transcript, mix_wav_path)) => {
            let backend=app.state::<Backend>();
            let saved=jobs::edit(&backend.paths.jobs_dir,&args.token,|job| {
                job.transcript=Some(transcript.clone()); job.transcription_pending=false;job.extra.remove("meetingError");
                job.mix_wav_path=mix_wav_path.clone();
                job.extra.insert("meetingWarning".into(),serde_json::json!(if !transcript.utterances.iter().any(|u|u.speaker.as_deref()==Some("Jag")) {"Ingen mikrofontext hittades. Lyssna på Min mikrofon och prova att transkribera om."} else {""}));
                Ok(())
            });
            if let Err(e)=saved {
                let _=app.emit("avskrift:meeting-failed",serde_json::json!({"token":args.token,"error":format!("Kunde inte spara transkriptet: {e}")}));
                return;
            }
            let _ = app.emit(
                "avskrift:meeting-done",
                serde_json::json!({
                    "token": args.token,
                    "transcript": transcript,
                    "micWavPath": files.mic_wav,
                    "systemWavPath": files.sys_wav,
                    "mixWavPath": mix_wav_path,
                    "durationS": files.duration_s,
                    "separatingVoices": args.separate_voices,
                }),
            );
            if args.separate_voices {
                separate_finished_meeting(app, &args, &files.sys_wav, transcript);
            }
        }
        Err(e) => {
            let backend=app.state::<Backend>();
            let _=jobs::edit(&backend.paths.jobs_dir,&args.token,|job|{job.extra.insert("meetingError".into(),e.to_string().into());Ok(())});
            let _ =
                app.emit("avskrift:meeting-failed", serde_json::json!({ "token": args.token, "error": e.to_string() }));
        }
    }
}

/// After a meeting's text is done: tell its participants apart in the background (minutes for a long
/// meeting) and store the result, unless the text was edited meanwhile. Reports through
/// `avskrift:meeting-voices` with `status` "done" (with the transcript), "skipped" or "failed".
fn separate_finished_meeting(app: &AppHandle, args: &StopMeetingArgs, sys_wav: &str, transcript: Transcript) {
    let emit_voices = |payload: serde_json::Value| {
        let mut payload = payload;
        payload["token"] = args.token.clone().into();
        let _ = app.emit("avskrift:meeting-voices", payload);
    };
    let backend = app.state::<Backend>();
    let result = split_meeting_voices(app, sys_wav, transcript.utterances.clone(), args.num_speakers, &|_: &str| {}, &|_| {})
        .and_then(|utterances| {
            let split = Transcript { utterances, ..transcript.clone() };
            let mut applied = false;
            let job = jobs::edit(&backend.paths.jobs_dir, &args.token, |job| {
                if job.transcript.as_ref().map(|t| &t.utterances) != Some(&transcript.utterances) {
                    return Ok(()); // edited or re-transcribed meanwhile: never overwrite that
                }
                job.transcript = Some(split.clone());
                for u in &split.utterances {
                    if let Some(n) = u.speaker.as_deref().and_then(|s| s.strip_prefix("TALARE_")) {
                        job.speaker_labels.entry(format!("TALARE_{n}")).or_insert_with(|| format!("Talare {n}"));
                    }
                }
                applied = true;
                Ok(())
            })?;
            Ok((applied, split, job.speaker_labels))
        });
    match result {
        Ok((true, split, labels)) => emit_voices(serde_json::json!({ "status": "done", "transcript": split, "speakerLabels": labels })),
        Ok((false, ..)) => emit_voices(serde_json::json!({
            "status": "skipped",
            "error": "Texten ändrades innan deltagarna hann skiljas åt. Välj Skilj på deltagarna när du vill.",
        })),
        Err(e) => emit_voices(serde_json::json!({ "status": "failed", "error": format!("Deltagarna kunde inte skiljas åt: {e}") })),
    }
}

/// Build a meeting's transcript ("Jag" / "Mötet"), plus the echo-cleaned playback mix. In LIVE mode
/// the worker is given a short grace period to drain its remaining queue; if it kept up we use its
/// live results, but if it lagged badly (weak hardware) we abort it and batch-transcribe the WAVs
/// instead — one coherent pass with a progress bar, rather than a slow silent per-chunk catch-up.
fn build_meeting(
    app: &AppHandle,
    worker: Option<MeetingWorker>,
    files: &capture::MeetingFiles,
    args: &StopMeetingArgs,
) -> anyhow::Result<(Transcript, Option<String>)> {
    if let Some(error)=&files.capture_error {
        if let Some((handle,abort))=worker {abort.store(true,Ordering::Relaxed);let _=handle.join();}
        anyhow::bail!("{error} Inspelningen kan vara ofullständig; sparade delar finns kvar.");
    }
    let progress = |msg: &str| {
        let _ = app.emit("avskrift:meeting-progress", serde_json::json!({ "token": args.token, "msg": msg }));
    };

    let (utterances, mix_wav_path) = if let Some((handle, abort)) = worker {
        progress("Slutför transkribering…");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !handle.is_finished() && !files.live_overflowed && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let caught_up = handle.is_finished() && !files.live_overflowed;
        if !caught_up {
            abort.store(true, Ordering::Relaxed); // stop the slow per-chunk drain; we'll batch instead
        }
        let live = handle.join().map_err(|_| anyhow::anyhow!("transkriberingstråden kraschade"))?;
        save_provisional(app, args, &live.utterances);
        if caught_up && live.complete() {
            progress("Skapar uppspelningsmix…");
            (
                align::from_labeled(live.utterances),
                write_meeting_mix(&files.mic_wav, &files.sys_wav, false),
            )
        } else {
            // Keep what was transcribed live; only the parts it missed are transcribed now.
            complete_meeting(app, live, files, args)?
        }
    } else {
        // "Efter mötet"-läge: nothing was transcribed live — transcribe both source WAVs now.
        progress("Transkriberar mötet…");
        transcribe_meeting_wavs(app, &files.mic_wav, &files.sys_wav, &args.model, &args.language, false, false)?
    };

    let transcript =
        Transcript { utterances, language: args.language.clone(), model: args.model.clone(), diarized: true };

    Ok((transcript, mix_wav_path))
}

/// Store and announce the live result as a provisional transcript while the rest is completed, so the
/// meeting can be read right after stop and survives an app restart. Never touches a finalised job.
fn save_provisional(app: &AppHandle, args: &StopMeetingArgs, utterances: &[transcript::Utterance]) {
    if utterances.is_empty() { return; }
    let transcript = Transcript {
        utterances: align::from_labeled(utterances.to_vec()),
        language: args.language.clone(),
        model: args.model.clone(),
        diarized: true,
    };
    let backend = app.state::<Backend>();
    let saved = jobs::edit(&backend.paths.jobs_dir, &args.token, |job| {
        if job.transcription_pending { job.transcript = Some(transcript.clone()); }
        Ok(())
    });
    if saved.is_ok_and(|job| job.transcription_pending) {
        let _ = app.emit("avskrift:meeting-provisional", serde_json::json!({ "token": args.token, "transcript": transcript }));
    }
}

/// Finish a meeting whose live run lagged or missed chunks: transcribe only the ranges it did not
/// cover (see [`meeting::missing`]) and merge them with the live utterances.
fn complete_meeting(
    app: &AppHandle,
    live: meeting::LiveResult,
    files: &capture::MeetingFiles,
    args: &StopMeetingArgs,
) -> anyhow::Result<(Vec<transcript::Utterance>, Option<String>)> {
    let backend = app.state::<Backend>();
    let model_path = backend.paths.speech_file(&args.model);
    let progress = |msg: &str| {
        let _ = app.emit("avskrift:meeting-progress", serde_json::json!({ "token": args.token, "msg": msg }));
    };
    let mic = meeting::load_channel(&files.mic_wav, "mikrofonspåret")?;
    let sys = meeting::load_channel(&files.sys_wav, "mötesljudet")?;
    let utterances = meeting::fill_missing(
        live,
        mic.as_deref(),
        sys.as_deref(),
        |part, base, span| {
            let app_pct = app.clone();
            Transcriber::new().transcribe(&args.model, &model_path, part, &args.language, false, false, &|_: &str| {}, move |p| {
                let _ = app_pct.emit("avskrift:percent", base + span * p / 100);
            })
        },
        |is_mic, from| {
            let at = from as u64;
            progress(&format!(
                "Transkriberar det som saknas: {} från {}:{:02}…",
                if is_mic { "din röst" } else { "mötet" },
                at / 60,
                at % 60
            ));
        },
    )?;
    progress("Skapar uppspelningsmix…");
    let mix = match (mic.as_deref(), sys.as_deref()) {
        (Some(m), Some(s)) => write_meeting_mix_samples(m, s, &files.sys_wav),
        _ => None,
    };
    Ok((utterances, mix))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiarizeMeetingArgs {
    system_wav_path: String,
    num_speakers: Option<usize>,
}

/// Split the current meeting transcript's "Mötet" utterances into distinct speakers (TALARE_1..) by
/// diarising the system-audio WAV; "Jag" (the mic) is left untouched.
#[tauri::command]
async fn diarize_meeting(app: AppHandle, args: DiarizeMeetingArgs, work_id: Option<String>) -> Result<Transcript, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || run_diarize_meeting(&app, args)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn run_diarize_meeting(app: &AppHandle, args: DiarizeMeetingArgs) -> anyhow::Result<Transcript> {
    let backend = app.state::<Backend>();
    let progress = |m: &str| emit(app, m);

    let current = backend
        .transcript
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| anyhow::anyhow!("Inget mötestranskript att separera."))?;

    let transcript = Transcript {
        utterances: split_meeting_voices(app, &args.system_wav_path, current.utterances, args.num_speakers, &progress, &|p| {
            let _ = app.emit("avskrift:percent", p);
        })?,
        language: current.language,
        model: current.model,
        diarized: true,
    };
    *backend.transcript.lock().unwrap() = Some(transcript.clone());
    progress("Klar");
    Ok(transcript)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeparateSpeakersArgs {
    /// The transcribed recording.
    audio_path: String,
    num_speakers: Option<usize>,
    /// The transcript as it is now, with the user's edits.
    transcript: Transcript,
}

/// Split a transcribed file into speakers again, for example with the right number once the
/// introductions are read, without transcribing it again: the recording is diarised anew and every
/// utterance gets the speaker it overlaps most. Text, edits and word times are kept.
#[tauri::command]
async fn separate_speakers(app: AppHandle, args: SeparateSpeakersArgs, work_id: Option<String>) -> Result<Transcript, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || run_separate_speakers(&app, args)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn run_separate_speakers(app: &AppHandle, args: SeparateSpeakersArgs) -> anyhow::Result<Transcript> {
    let backend = app.state::<Backend>();
    let progress = |m: &str| emit(app, m);
    let percent = |p: i32| {
        let _ = app.emit("avskrift:percent", p);
    };
    let audio_path = Path::new(&args.audio_path);
    let voices = match kept_voices(&backend, audio_path) {
        Some(voices) => voices,
        None => {
            progress("Läser ljudfil…");
            let audio = audio::load(audio_path)
                .map_err(|e| anyhow::anyhow!("Ljudfilen kunde inte läsas: {e}. Finns den kvar på samma plats?"))?;
            analyze_voices(&backend, audio_path, &audio.samples, &progress, &percent)?
        }
    };
    let turns = voices.turns(args.num_speakers.filter(|&n| n > 0))?;
    let transcript = Transcript {
        utterances: align::resplit_speakers(args.transcript.utterances, &turns),
        diarized: true,
        ..args.transcript
    };
    work::commit(|| *backend.transcript.lock().unwrap() = Some(transcript.clone()))?;
    progress("Klar");
    Ok(transcript)
}

/// Split a meeting's "Mötet" (and any earlier "TALARE_n") utterances into the people heard in the
/// system WAV. `num_speakers` is how many there were besides you; `None` guesses.
fn split_meeting_voices(
    app: &AppHandle,
    sys_wav: &str,
    utterances: Vec<transcript::Utterance>,
    num_speakers: Option<usize>,
    progress: &dyn Fn(&str),
    percent: &dyn Fn(i32),
) -> anyhow::Result<Vec<transcript::Utterance>> {
    if !utterances.iter().any(|u| u.speaker.as_deref().is_some_and(|s| s == "Mötet" || s.starts_with("TALARE_"))) {
        return Ok(utterances);
    }
    let backend = app.state::<Backend>();
    let sys_path = Path::new(sys_wav);
    let voices = match kept_voices(&backend, sys_path) {
        Some(voices) => voices,
        None => {
            progress("Läser mötesljud…");
            let audio = audio::load(sys_path)?;
            progress("Identifierar mötesröster…");
            analyze_voices(&backend, sys_path, &audio.samples, progress, percent)?
        }
    };
    let turns = voices.turns(num_speakers.filter(|&n| n > 0))?;
    Ok(align::split_meeting_speakers(utterances, &turns, "Mötet"))
}

/// Diarise a recording (`samples`, read from `audio_path`) and keep what it learned about the voices,
/// so another speaker count for the same recording later takes seconds instead of minutes.
fn analyze_voices(
    backend: &Backend,
    audio_path: &Path,
    samples: &[f32],
    progress: &dyn Fn(&str),
    percent: &dyn Fn(i32),
) -> anyhow::Result<diarize::Voices> {
    let p = &backend.paths;
    let voices = diarize::analyze(&p.diar_segmentation, &p.diar_embedding, samples, progress, percent)?;
    diarize::cache::store(&p.voices_dir(), audio_path, [&p.diar_segmentation, &p.diar_embedding], &voices);
    Ok(voices)
}

/// The voices of a recording diarised before, if it and the models are unchanged.
fn kept_voices(backend: &Backend, audio_path: &Path) -> Option<diarize::Voices> {
    let p = &backend.paths;
    diarize::cache::load(&p.voices_dir(), audio_path, [&p.diar_segmentation, &p.diar_embedding])
}

/// Batch-transcribe a meeting's two source WAVs (mic = "Jag", system = "Mötet") with `model` and
/// merge them into one time-ordered, speaker-labelled list. A missing or empty WAV simply
/// contributes nothing. Shared by `stop_meeting` ("efter mötet") and `retranscribe_meeting`.
/// Derive the mixed-playback path `…-mix.wav` from the system WAV path `…-system.wav`.
fn mix_path_for(sys_wav: &str) -> Option<String> {
    if sys_wav.ends_with("-system.wav") {
        return Some(sys_wav.replace("-system.wav", "-mix.wav"));
    }
    let p = Path::new(sys_wav);
    Some(p.with_file_name(format!("{}-mix.wav", p.file_stem()?.to_str()?)).to_string_lossy().to_string())
}

/// Write a single mixed playback WAV (your echo-cleaned mic + the meeting) so a recording can be
/// played back as one track with both voices and no echo. Returns the written path, or None if the
/// source streams are missing/empty or writing failed (playback then falls back to the system WAV).
fn write_meeting_mix(mic_wav: &str, sys_wav: &str, echo_cancel: bool) -> Option<String> {
    let mic = audio::load(Path::new(mic_wav)).ok().filter(|a| !a.samples.is_empty())?.samples;
    let sys = audio::load(Path::new(sys_wav)).ok().filter(|a| !a.samples.is_empty())?.samples;
    let cleaned = if echo_cancel { aec::cancel_echo(&mic, &sys) } else { mic };
    write_meeting_mix_samples(&cleaned, &sys, sys_wav)
}

fn write_meeting_mix_samples(mic: &[f32], sys: &[f32], sys_wav: &str) -> Option<String> {
    let out = mix_path_for(sys_wav)?;
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: audio::TARGET_SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&out, spec).ok()?;
    // Stream the sum directly to the WAV writer; no third full-length audio buffer.
    for i in 0..mic.len().max(sys.len()) {
        let s = mic.get(i).copied().unwrap_or(0.0) + sys.get(i).copied().unwrap_or(0.0);
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16).ok()?;
    }
    w.finalize().ok()?;
    Some(out)
}

#[cfg(test)]
mod meeting_mix_tests {
    #[test]
    fn streaming_mix_preserves_clipping_padding_and_sample_count() {
        let mic = [0.8, -0.8, 0.3];
        let sys = [0.8, -0.8, -0.1, 0.2];
        let source = std::env::temp_dir().join(format!("avskrift-mix-test-{}.wav", std::process::id()));
        let result = super::write_meeting_mix_samples(&mic, &sys, source.to_str().unwrap()).unwrap();
        let mut reader = hound::WavReader::open(&result).unwrap();
        let actual: Vec<i16> = reader.samples().map(Result::unwrap).collect();
        let expected: Vec<i16> = crate::aec::mix(&mic, &sys).iter().map(|s| (s * 32767.0) as i16).collect();
        assert_eq!(actual, expected);
        drop(reader);
        std::fs::remove_file(result).unwrap();
    }
}

fn transcribe_meeting_wavs(
    app: &AppHandle,
    mic_wav: &str,
    sys_wav: &str,
    model: &str,
    language: &str,
    word_timestamps: bool,
    echo_cancel: bool,
) -> anyhow::Result<(Vec<transcript::Utterance>, Option<String>)> {
    let backend = app.state::<Backend>();
    let model_path = backend.paths.speech_file(model);
    let progress = |m: &str| emit(app, m);

    let mut mic_samples = meeting::load_channel(mic_wav, "mikrofonspåret")?;
    let sys_samples = meeting::load_channel(sys_wav, "mötesljudet")?;

    // Echo cancellation: strip the meeting audio that leaked into the mic (speakers → mic) before
    // transcribing "Jag", so the other person stops appearing in your track. Falls back internally
    // to the untouched mic if it didn't help.
    if echo_cancel {
        if let (Some(mic), Some(sys)) = (mic_samples.as_ref(), sys_samples.as_ref()) {
            progress("Tar bort eko ur mikrofonen…");
            mic_samples = Some(aec::cancel_echo(mic, sys));
        }
    }

    let transcribe_samples =
        |samples: &[f32], label: &str, base: i32, span: i32| -> anyhow::Result<Vec<transcript::Utterance>> {
            let app_pct = app.clone();
            let raw = {
                let mut tr = Transcriber::new();
                tr.transcribe(model, &model_path, samples, language, word_timestamps, false, &progress, move |p| {
                    let _ = app_pct.emit("avskrift:percent", base + span * p / 100);
                })?
            };
            Ok(meeting::utterances(raw,samples.len(),label,0.0))
        };

    let mut utts = Vec::new();
    if let Some(mic) = mic_samples.as_ref() {
        progress("Transkriberar din röst…");
        if meeting::has_audio(mic,16000) {
            let mut prepared=mic.clone(); meeting::prepare_mic(&mut prepared);
            utts.extend(transcribe_samples(&prepared, "Jag", 0, 50)?);
        }
    }
    if let Some(sys) = sys_samples.as_ref() {
        progress("Transkriberar mötet…");
        if meeting::has_audio(sys,16000) { utts.extend(transcribe_samples(sys, "Mötet", 50, 50)?); }
    }
    // Reuse the decoded, echo-cleaned audio instead of decoding and cancelling echo a second time.
    progress("Skapar uppspelningsmix…");
    let mix = match (mic_samples.as_deref(), sys_samples.as_deref()) {
        (Some(mic), Some(sys)) => write_meeting_mix_samples(mic, sys, sys_wav),
        _ => None,
    };
    Ok((align::from_labeled(utts), mix))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetranscribeMeetingArgs {
    mic_wav_path: Option<String>,
    system_wav_path: Option<String>,
    /// Whisper model id to re-transcribe with — typically a larger/better one than the live run.
    model: String,
    /// ISO code or "auto".
    language: String,
    /// Remove the meeting audio that bled into the mic (speakers → mic) before transcribing "Jag".
    #[serde(default)]
    echo_cancel: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RetranscribeResult {
    transcript: Transcript,
    /// Rebuilt mixed playback track (mic + meeting, echo removed), if it could be built.
    mix_wav_path: Option<String>,
}

/// Re-transcribe a finished meeting from its saved source WAVs with a chosen Whisper model: a full
/// batch pass (better than the live/chunked run, especially with a larger model), re-merged into
/// "Jag" / "Mötet" and stored. Run `diarize_meeting` afterwards to re-split "Mötet" into speakers.
#[tauri::command]
async fn retranscribe_meeting(app: AppHandle, args: RetranscribeMeetingArgs) -> Result<RetranscribeResult, String> {
    tauri::async_runtime::spawn_blocking(move || run_retranscribe_meeting(&app, args))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn run_retranscribe_meeting(app: &AppHandle, args: RetranscribeMeetingArgs) -> anyhow::Result<RetranscribeResult> {
    let mic = args.mic_wav_path.unwrap_or_default();
    let sys = args.system_wav_path.unwrap_or_default();
    if mic.is_empty() && sys.is_empty() {
        anyhow::bail!("Det här mötet har inga sparade ljudfiler att transkribera om.");
    }
    let (utterances, mix_wav_path) =
        transcribe_meeting_wavs(app, &mic, &sys, &args.model, &args.language, true, args.echo_cancel)?;
    if utterances.is_empty() {
        anyhow::bail!("Inget ljud kunde transkriberas – ljudfilerna saknas eller är tomma.");
    }
    let transcript =
        Transcript { utterances, language: args.language.clone(), model: args.model.clone(), diarized: true };
    let backend = app.state::<Backend>();
    *backend.transcript.lock().unwrap() = Some(transcript.clone());
    emit(app, "Klar");
    Ok(RetranscribeResult { transcript, mix_wav_path })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AskArgs {
    question: String,
    transcript_text: String,
    model: String,
}

/// Answer a free-text question strictly from a transcript (reuses the summariser's Qwen model).
#[tauri::command]
async fn ask_transcript(app: AppHandle, args: AskArgs, work_id: Option<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || run_ask(&app, args)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn run_ask(app: &AppHandle, args: AskArgs) -> anyhow::Result<String> {
    let backend = app.state::<Backend>();
    let progress = |m: &str| emit(app, m);

    let (gguf, tok) = backend.paths.summary_files(&args.model);
    if !gguf.exists() || !tok.exists() {
        return Err(anyhow::anyhow!("Modellen '{}' är inte nedladdad. Hämta den först.", args.model));
    }
    let mut guard = backend.summarizer.lock().unwrap();
    let needs_load = !matches!(&*guard, Some((cur, _)) if *cur == args.model);
    if needs_load {
        progress(&format!("Laddar modell ({})…", args.model));
        *guard = None;
        *guard = Some((args.model.clone(), Summarizer::load(&gguf, &tok)?));
    }
    let (_, summarizer) = guard.as_ref().unwrap();
    summarizer.answer(&args.question, &args.transcript_text, &progress)
}

// ---- Recording ----

/// Persist a recording captured in the webview to a temp file and return its path, so the existing
/// `transcribe` pipeline can pick it up like any other audio file. The webview sends the 16-bit PCM
/// WAV as a **base64 string** (not a byte-per-element JS array): the old `Vec<u8>` form was serialized
/// to JSON one number per byte, which froze the app on stop for anything longer than a minute or two.
/// Runs the decode + disk write on a blocking thread so a large write can't stall the UI thread.
#[tauri::command]
async fn save_recording(data: String) -> Result<String, String> {
    if data.is_empty() {
        return Err("ingen inspelning att spara".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data.as_bytes())
            .map_err(|e| format!("ogiltig inspelningsdata: {e}"))?;
        // A bare WAV header is 44 bytes; anything at or below that carries no audio.
        if bytes.len() <= 44 {
            return Err("inspelningen innehåller inget ljud".to_string());
        }
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let path = std::env::temp_dir().join(format!("avskrift-inspelning-{ts}.wav"));
        std::fs::write(&path, &bytes).map_err(|e| format!("kunde inte spara inspelningen: {e}"))?;
        Ok(path.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---- Editing & projects ----

/// Replace the stored transcript with an edited copy (e.g. after the user fixed ASR errors or
/// renamed speakers). All downstream steps — anonymisation, summarisation, export — use this.
#[tauri::command]
fn update_transcript(backend: State<Backend>, transcript: Transcript) {
    *backend.transcript.lock().unwrap() = Some(transcript);
}

/// A saved project: the transcript plus the UI's speaker-label overrides. Audio is referenced by
/// path, not embedded, to keep project files small.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    version: u32,
    transcript: Transcript,
    #[serde(default)]
    speaker_labels: BTreeMap<String, String>,
    #[serde(default)]
    audio_path: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveProjectArgs {
    path: String,
    speaker_labels: BTreeMap<String, String>,
    audio_path: Option<String>,
}

/// Save the current transcript + labels to a `.avskrift` JSON project file.
#[tauri::command]
fn save_project(backend: State<Backend>, args: SaveProjectArgs) -> Result<(), String> {
    let guard = backend.transcript.lock().unwrap();
    let transcript = guard.as_ref().ok_or_else(|| "det finns inget transkript att spara".to_string())?.clone();
    let project = Project { version: 1, transcript, speaker_labels: args.speaker_labels, audio_path: args.audio_path };
    let json = serde_json::to_string_pretty(&project).map_err(|e| e.to_string())?;
    storage::atomic_write(Path::new(&args.path), json.as_bytes()).map_err(|e| format!("kunde inte spara projektet: {e}"))
}

/// Open a `.avskrift` project file; loads its transcript into backend state and returns it (with
/// labels and audio path) so the UI can restore the session.
#[tauri::command]
fn open_project(backend: State<Backend>, path: String) -> Result<Project, String> {
    let json = std::fs::read_to_string(&path).map_err(|e| format!("kunde inte läsa projektet: {e}"))?;
    let project: Project = serde_json::from_str(&json).map_err(|e| format!("ogiltig projektfil: {e}"))?;
    *backend.transcript.lock().unwrap() = Some(project.transcript.clone());
    Ok(project)
}

// ---- Anonymisation (reuses the Avidentifierare engine over the transcript) ----

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnonArgs {
    /// Utterance texts in order (possibly edited in the UI).
    texts: Vec<String>,
    enabled: Vec<Category>,
    terms: Vec<String>,
    use_ai: bool,
}

#[tauri::command]
async fn anonymize(app: AppHandle, args: AnonArgs, work_id: Option<String>) -> Result<AnalyzeResult, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || {
        let backend = app.state::<Backend>();
        let progress = |m: &str| emit(&app, m);
        backend.engine.analyze_segments(args.texts, args.enabled, args.terms, args.use_ai, &progress)
    }))
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Masked text per utterance for the last anonymisation (for in-UI preview / copy).
#[tauri::command]
fn anonymized_segments(backend: State<Backend>, rejected: Vec<usize>) -> Result<Vec<String>, String> {
    backend.engine.anonymized_segments(rejected).map_err(|e| e.to_string())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManualSpanArgs {
    start: usize,
    end: usize,
    /// Category key (snake_case, e.g. "personnummer", "ovrigt").
    category: String,
    custom: Option<String>,
}

/// Add a manual mask the user created by clicking a word. Returns the rebuilt analysis (span ids
/// are renumbered, so the frontend resets its rejected set).
#[tauri::command]
fn add_manual_span(backend: State<Backend>, args: ManualSpanArgs) -> Result<AnalyzeResult, String> {
    let category: Category =
        serde_json::from_value(serde_json::Value::String(args.category)).map_err(|_| "okänd kategori".to_string())?;
    backend.engine.add_manual_span(args.start, args.end, category, args.custom).map_err(|e| e.to_string())
}

// ---- Standalone de-identify (arbitrary pasted text or a loaded .txt/.md/.docx, no transcript) ----

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnalyzeDocArgs {
    /// Pasted text, used when `path` is None.
    #[serde(default)]
    text: Option<String>,
    /// A .txt/.md/.docx file to load and analyse instead of `text`.
    #[serde(default)]
    path: Option<String>,
    enabled: Vec<Category>,
    terms: Vec<String>,
    use_ai: bool,
}

/// Analyse standalone text or a document (not the transcript). Sets `engine.last`, so
/// `copy_anonymized`/`export_anonymized` then work exactly like the transcript path does.
#[tauri::command]
async fn analyze_document(app: AppHandle, args: AnalyzeDocArgs, work_id: Option<String>) -> Result<AnalyzeResult, String> {
    tauri::async_runtime::spawn_blocking(move || work::run(work_id, || -> anyhow::Result<AnalyzeResult> {
        let backend = app.state::<Backend>();
        let progress = |m: &str| emit(&app, m);
        let AnalyzeDocArgs { text, path, enabled, terms, use_ai } = args;
        match (path, text) {
            (Some(p), _) => backend.engine.analyze_file(PathBuf::from(p), enabled, terms, use_ai, &progress),
            (None, Some(t)) => backend.engine.analyze_text(t, enabled, terms, use_ai, &progress),
            (None, None) => Err(anyhow::anyhow!("ingen text eller fil angiven")),
        }
    }))
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Load a .txt/.md/.docx into plain text (the summarise file source + a source preview).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LoadedDocInfo {
    text: String,
    has_tables: bool,
}

#[tauri::command]
fn load_document(path: String) -> Result<LoadedDocInfo, String> {
    let doc = docio::load(Path::new(&path)).map_err(|e| e.to_string())?;
    Ok(LoadedDocInfo { text: doc.text, has_tables: doc.has_tables })
}

/// Masked full text of the last standalone analysis (for copy-to-clipboard).
#[tauri::command]
fn copy_anonymized(backend: State<Backend>, rejected: Vec<usize>) -> Result<String, String> {
    backend.engine.anonymized_text(rejected).map_err(|e| e.to_string())
}

/// Export the last standalone analysis to .txt or .docx (format chosen by extension).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportAnonArgs {
    path: String,
    rejected: Vec<usize>,
}

#[tauri::command]
fn export_anonymized(backend: State<Backend>, args: ExportAnonArgs) -> Result<(), String> {
    backend.engine.export(PathBuf::from(args.path), args.rejected).map_err(|e| e.to_string())
}

// ---- Export ----

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportArgs {
    path: String,
    /// Apply anonymisation (uses the last `anonymize` result), or export the raw transcript.
    anonymize: bool,
    /// Span ids the reviewer turned off (only relevant when `anonymize`).
    rejected: Vec<usize>,
    /// Speaker id -> display name overrides.
    speaker_labels: BTreeMap<String, String>,
    /// For VTT only: emit one cue per word (requires a word-timestamped transcript). Raw text only.
    #[serde(default)]
    word_level: bool,
    /// Prefix each utterance with a `[mm:ss]` timestamp in txt/docx export.
    #[serde(default)]
    timestamps: bool,
}

#[tauri::command]
fn export_transcript(backend: State<Backend>, args: ExportArgs) -> Result<(), String> {
    export_inner(&backend, args).map_err(|e| e.to_string())
}

/// Render without writing. The UI keeps this snapshot until the user copies or saves it.
#[tauri::command]
fn preview_transcript(backend: State<Backend>, args: ExportArgs) -> Result<String, String> {
    let guard = backend.transcript.lock().unwrap();
    let transcript = guard.as_ref().ok_or("Det finns inget transkript att exportera.")?;
    let masked = if args.anonymize {
        Some(backend.engine.anonymized_segments(args.rejected).map_err(|e| e.to_string())?)
    } else { None };
    let texts = masked.as_deref();
    let labels = &args.speaker_labels;
    Ok(match ext(Path::new(&args.path)).as_deref() {
        Some("srt") => transcript.to_srt(texts, labels),
        Some("json") => transcript.to_json(texts, labels),
        Some("vtt") if args.word_level && !args.anonymize => transcript.to_vtt_words(labels),
        Some("vtt") => transcript.to_vtt(texts, labels),
        Some("docx") if args.timestamps => transcript.to_docx_paragraphs_timed(texts, labels).join("\n"),
        Some("docx") => transcript.to_docx_paragraphs(texts, labels).join("\n"),
        _ if args.timestamps => transcript.to_text_timed(texts, labels),
        _ => transcript.to_text(texts, labels),
    })
}

fn export_inner(backend: &Backend, args: ExportArgs) -> anyhow::Result<()> {
    let guard = backend.transcript.lock().unwrap();
    let transcript = guard.as_ref().ok_or_else(|| anyhow::anyhow!("det finns inget transkript att exportera"))?;

    // When anonymising, fetch masked text per utterance so timestamps & speakers are preserved.
    let masked: Option<Vec<String>> =
        if args.anonymize { Some(backend.engine.anonymized_segments(args.rejected)?) } else { None };
    let texts = masked.as_deref();
    let labels = &args.speaker_labels;
    let out = PathBuf::from(&args.path);

    match ext(&out).as_deref() {
        Some("srt") => docio::save_text(&out, &transcript.to_srt(texts, labels))?,
        Some("json") => docio::save_text(&out, &transcript.to_json(texts, labels))?,
        Some("vtt") if args.word_level && !args.anonymize => docio::save_text(&out, &transcript.to_vtt_words(labels))?,
        Some("vtt") => docio::save_text(&out, &transcript.to_vtt(texts, labels))?,
        Some("docx") if args.timestamps => docio::save_docx(&out, &transcript.to_docx_paragraphs_timed(texts, labels))?,
        Some("docx") => docio::save_docx(&out, &transcript.to_docx_paragraphs(texts, labels))?,
        _ if args.timestamps => docio::save_text(&out, &transcript.to_text_timed(texts, labels))?,
        _ => docio::save_text(&out, &transcript.to_text(texts, labels))?, // txt / default
    }
    Ok(())
}

fn ext(p: &Path) -> Option<String> {
    p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveSummaryArgs {
    path: String,
    /// The (edited) summary draft.
    text: String,
    /// Also append the full transcript below the summary (combined document).
    #[serde(default)]
    include_transcript: bool,
    /// Timestamps on the appended transcript.
    #[serde(default)]
    timestamps: bool,
    #[serde(default)]
    speaker_labels: BTreeMap<String, String>,
    /// The text is markdown (summaries, meeting notes): Word gets real headings, lists and tables.
    /// Transcripts are not, so each of their lines stays its own paragraph.
    #[serde(default)]
    markdown: bool,
}

/// Save an (edited) summary draft as plain text or .docx, optionally with the full transcript
/// appended (combined "protokoll + transkript" document). Markdown is written as-is in txt; in docx
/// each line becomes a paragraph (headings kept as literal text in v1).
#[tauri::command]
fn save_summary(backend: State<Backend>, args: SaveSummaryArgs) -> Result<(), String> {
    let mut text = args.text;
    if args.include_transcript {
        let guard = backend.transcript.lock().unwrap();
        if let Some(t) = guard.as_ref() {
            let body = if args.timestamps {
                t.to_text_timed(None, &args.speaker_labels)
            } else {
                t.to_text(None, &args.speaker_labels)
            };
            text.push_str("\n\n## Transkript\n\n");
            text.push_str(&body);
        }
    }
    let out = PathBuf::from(&args.path);
    let res = match ext(&out).as_deref() {
        Some("docx") if args.markdown => docio::save_built(&out, markdown_docx::build(&text)),
        Some("docx") => {
            let paragraphs: Vec<String> = text.lines().map(|l| l.to_string()).collect();
            docio::save_docx(&out, &paragraphs)
        }
        _ => docio::save_text(&out, &text),
    };
    res.map_err(|e| e.to_string())
}

// ---- Jobs / history (auto-saved past work) ----

#[tauri::command]
fn restore_review(backend: State<Backend>, snapshot: engine::ReviewSnapshot, expected_text: String) -> Result<AnalyzeResult, String> {
    backend.engine.restore_review(snapshot,expected_text).map_err(|e| e.to_string())
}
#[tauri::command]
fn list_job_versions(backend: State<Backend>, id: String) -> Result<Vec<jobs::VersionMeta>,String> {
    jobs::versions(&backend.paths.jobs_dir,&id).map_err(|e| e.to_string())
}
#[tauri::command]
fn open_job_version(backend: State<Backend>, id: String, version: String) -> Result<jobs::Job,String> {
    jobs::open_version(&backend.paths.jobs_dir,&id,&version).map_err(|e| e.to_string())
}
#[tauri::command]
async fn checkpoint_job(app: AppHandle, id: String) -> Result<(),String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::checkpoint(&backend.paths.jobs_dir,&id).map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}
#[tauri::command]
async fn restore_job_version(app: AppHandle, id: String, version: String, now: String) -> Result<(),String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::restore(&backend.paths.jobs_dir,&id,&version,now).map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}

#[tauri::command]
async fn list_jobs(app: AppHandle) -> Result<Vec<jobs::JobMeta>, String> {
    let dir = app.state::<Backend>().paths.jobs_dir.clone();
    tauri::async_runtime::spawn_blocking(move || jobs::list(&dir)).await.map_err(|e| e.to_string())
}

/// Explicit refresh can rebuild derived data without touching project files or versions.
#[tauri::command]
async fn refresh_library(app: AppHandle) -> Result<usize, String> {
    let dir = app.state::<Backend>().paths.jobs_dir.clone();
    tauri::async_runtime::spawn_blocking(move || jobs::rebuild_index(&dir))
        .await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
}

/// Full-text search over jobs (title, category, transcript, summary, source). Empty query = all.
#[tauri::command]
async fn search_jobs(app: AppHandle, query: String) -> Result<Vec<jobs::JobMeta>, String> {
    let dir = app.state::<Backend>().paths.jobs_dir.clone();
    tauri::async_runtime::spawn_blocking(move || jobs::search(&dir, &query)).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn save_job(app: AppHandle, job: jobs::Job) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::save_keeping_category(&backend.paths.jobs_dir,job).map_err(|e|e.to_string())
    }).await.map_err(|e|e.to_string())?
}

#[tauri::command]
fn open_job(backend: State<Backend>, id: String) -> Result<jobs::Job, String> {
    jobs::open(&backend.paths.jobs_dir, &id).map_err(|e| e.to_string())
}

/// Rename a folder or collapse it into its parent (delete-folder) by rewriting the category prefix
/// on every job under it. `to` = "" moves jobs to the root.
#[tauri::command]
async fn move_folder(app: AppHandle, from: String, to: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::move_folder(&backend.paths.jobs_dir, &from, &to).map_err(|e| e.to_string())?;
        jobs::move_task_folder(&backend.paths.tasks_file, &from, &to).map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}

/// Rename / recategorise a job. Does not bump `updated_at`, so the History order is preserved.
#[tauri::command]
async fn update_job_meta(app: AppHandle, id: String, title: String, category: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::edit(&backend.paths.jobs_dir,&id,|job| {job.title=title;job.category=category;Ok(())})
            .map(|_|()).map_err(|e|e.to_string())
    }).await.map_err(|e|e.to_string())?
}

/// Delete a job's audio to reclaim space, keeping the transcript and everything else. Only files
/// Avskrift created are removed from disk; the user's own uploads are just dereferenced.
#[tauri::command]
async fn delete_job_audio(app: AppHandle, id: String) -> Result<jobs::Job, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend=app.state::<Backend>();
        jobs::edit(&backend.paths.jobs_dir,&id,|job| {
            remove_avskrift_audio(job,&backend.paths.meetings_dir);
            job.audio_path=None;job.mic_wav_path=None;job.mix_wav_path=None;Ok(())
        }).map_err(|e|e.to_string())
    }).await.map_err(|e|e.to_string())?
}

#[tauri::command]
async fn delete_job(app: AppHandle, id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        if let Ok(job) = jobs::open(&backend.paths.jobs_dir, &id) {
            remove_avskrift_audio(&job, &backend.paths.meetings_dir);
        }
        jobs::delete(&backend.paths.jobs_dir, &id).map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}

// ============================================================================
// Cross-project åtaganden (action items) overview
// ============================================================================

/// Every action across all jobs, plus the free-standing task store, flattened for the overview.
#[tauri::command]
async fn list_all_actions(app: AppHandle) -> Result<Vec<jobs::ActionRow>, String> {
    let backend = app.state::<Backend>();
    let (dir, file) = (backend.paths.jobs_dir.clone(), backend.paths.tasks_file.clone());
    tauri::async_runtime::spawn_blocking(move || jobs::all_actions(&dir, &file)).await.map_err(|e| e.to_string())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateJobActionArgs {
    job_id: String,
    index: usize,
    action: jobs::Action,
    updated_at: String,
}

/// Toggle/edit one job's action straight from the overview (writes back to that job's file).
#[tauri::command]
async fn update_job_action(app: AppHandle, args: UpdateJobActionArgs) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::set_job_action(&backend.paths.jobs_dir, &args.job_id, args.index, args.action, &args.updated_at)
            .map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddJobActionArgs {
    job_id: String,
    action: jobs::Action,
    updated_at: String,
}

/// Add a new action to an existing job from the overview.
#[tauri::command]
async fn add_job_action(app: AppHandle, args: AddJobActionArgs) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::add_job_action(&backend.paths.jobs_dir, &args.job_id, args.action, &args.updated_at)
            .map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteJobActionArgs {
    job_id: String,
    index: usize,
    updated_at: String,
}

/// Remove one job's action from the overview.
#[tauri::command]
async fn delete_job_action(app: AppHandle, args: DeleteJobActionArgs) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let backend = app.state::<Backend>();
        jobs::delete_job_action(&backend.paths.jobs_dir, &args.job_id, args.index, &args.updated_at)
            .map_err(|e| e.to_string())
    }).await.map_err(|e|e.to_string())?
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskArgs {
    task: jobs::StandaloneTask,
}

/// Create a free-standing task (not tied to any job).
#[tauri::command]
fn add_standalone_task(backend: State<Backend>, args: TaskArgs) -> Result<(), String> {
    jobs::add_task(&backend.paths.tasks_file, args.task).map_err(|e| e.to_string())
}

/// Toggle/edit a free-standing task.
#[tauri::command]
fn update_standalone_task(backend: State<Backend>, args: TaskArgs) -> Result<(), String> {
    jobs::update_task(&backend.paths.tasks_file, args.task).map_err(|e| e.to_string())
}

/// Delete a free-standing task by id.
#[tauri::command]
fn delete_standalone_task(backend: State<Backend>, id: String) -> Result<(), String> {
    jobs::delete_task(&backend.paths.tasks_file, &id).map_err(|e| e.to_string())
}

/// Remove audio files that Avskrift itself created — meeting WAVs in `meetings_dir`, or temporary
/// in-app recordings named `avskrift-inspelning-*`. The user's own uploaded files are left untouched.
fn remove_avskrift_audio(job: &jobs::Job, meetings_dir: &Path) {
    let temp = std::env::temp_dir();
    for p in [job.audio_path.as_deref(), job.mic_wav_path.as_deref(), job.mix_wav_path.as_deref()].into_iter().flatten()
    {
        let path = Path::new(p);
        let ours = path.starts_with(meetings_dir)
            || (path.starts_with(&temp)
                && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("avskrift-inspelning-")));
        if ours && path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            // Set before any ORT session, including NER. Pianissimo and NER share one pool.
            let pool=ort::environment::GlobalThreadPoolOptions::default()
                .with_intra_threads(num_cpus::get_physical().clamp(1,8))?
                .with_inter_threads(1)?.with_spin_control(true)?;
            if !ort::init().with_global_thread_pool(pool).commit() {
                return Err("ONNX-miljön har redan skapats".into());
            }
            let paths = models::resolve(app.handle());
            // PII "Övrigt (AI)" reuses the 1.5B Qwen — the bundled copy if present, otherwise the
            // downloadable summary 1.5B, so the lean installer can enable it via one download.
            let (pii_llm, pii_llm_tok) = paths.summary_files("qwen2.5-1.5b");
            let engine = Engine::new(PiiPaths {
                model: paths.ner_model.clone(),
                tokenizer: paths.ner_tokenizer.clone(),
                labels: paths.ner_labels.clone(),
                llm_model: pii_llm,
                llm_tokenizer: pii_llm_tok,
            });
            app.manage(Backend {
                engine,
                transcript: Mutex::new(None),
                summarizer: Mutex::new(None),
                meeting: Mutex::new(None),
                meeting_worker: Mutex::new(None),
                paths,
            });
            start_model_maintenance(app.handle().clone());
            dictation::setup(app.handle())?;
            let show = tauri::menu::MenuItem::with_id(app, "show", "Öppna AVskrift", true, None::<&str>)?;
            let quit = tauri::menu::MenuItem::with_id(app, "quit", "Avsluta AVskrift", true, None::<&str>)?;
            let menu = tauri::menu::Menu::with_items(app, &[&show, &quit])?;
            let mut tray = tauri::tray::TrayIconBuilder::new()
                .tooltip("AVskrift – lokal diktering")
                .menu(&menu)
                .on_menu_event(|app, event| {
                    if event.id.as_ref() == "quit" && !app.state::<dictation::Dictation>().is_active() {
                        app.exit(0);
                    } else if let Some(window) = app.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if window.app_handle().state::<dictation::Dictation>().is_active() {
                        api.prevent_close();
                        let _ = window.app_handle().emit("avskrift:dictation-close-blocked", ());
                    } else {
                        // The hidden indicator is a second window; closing main must still exit.
                        window.app_handle().exit(0);
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![pause_meeting, pause_work, updates::check_update, updates::install_update, model_download_links, import_model_files, refresh_library, begin_work, cancel_work, forget_work,
            create_template_draft, template_package, list_document_templates, save_document_template, import_document_template, export_document_template,
            dictation::dictation_snapshot,
            dictation::configure_dictation,
            dictation::toggle_dictation,
            dictation::cancel_dictation,
            dictation::edit_dictation,
            dictation::delete_dictation,
            runtime_memory_status,
            list_whisper_models,
            download_whisper_model,
            wordalign_status,
            download_wordalign_model,
            textklipp_probe,
            textklipp_import,
            textklipp_make_proxy,
            textklipp_list,
            textklipp_open,
            textklipp_save_edits,
            textklipp_preview,
            textklipp_waveform,
            textklipp_silences,
            textklipp_export,
            textklipp_media,
            textklipp_delete,
            list_summary_models,
            list_summary_templates,
            download_summary_model,
            summarize,
            create_grounded_draft,
            rewrite_dictation,
            transcribe,
            save_recording,
            organize_job,
            test_meeting_audio,
            meeting_levels,
            meeting_devices,
            start_meeting,
            stop_meeting,
            diarize_meeting,
            separate_speakers,
            retranscribe_meeting,
            ask_transcript,
            update_transcript,
            save_project,
            open_project,
            anonymize,
            anonymized_segments,
            add_manual_span,
            analyze_document,
            load_document,
            copy_anonymized,
            export_anonymized,
              export_transcript,
              preview_transcript,
            save_summary,
              list_jobs,
              restore_review,
              list_job_versions,
              open_job_version,
              checkpoint_job,
              restore_job_version,
            search_jobs,
            save_job,
            open_job,
            update_job_meta,
            move_folder,
            delete_job_audio,
            delete_job,
            list_all_actions,
            update_job_action,
            add_job_action,
            delete_job_action,
            add_standalone_task,
            update_standalone_task,
            delete_standalone_task,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
