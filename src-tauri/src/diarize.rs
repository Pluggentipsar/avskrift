//! Speaker diarisation: pyannote segmentation + a speaker-embedding model, with agglomerative
//! clustering into speakers.
//!
//! Produces speaker "turns" — time ranges each attributed to a cluster — which `align` then matches
//! against the transcript segments.
//!
//! This is a port of sherpa-onnx 1.12.9's `OfflineSpeakerDiarizationPyannoteImpl::Process`. We used
//! to call that through `sherpa_rs::diarize`, but its final labelling step calls
//! `TopkIndex(count, num_clusters, speakers_in_frame)`, and `TopkIndex` ran `std::partial_sort` with
//! `topk > size` whenever a frame had overlapping speech (2 speakers) but clustering produced one
//! cluster: `num_speakers = 1`, or fewer embeddings than requested speakers (fastcluster's
//! `cutree_k` then puts everything in cluster 0). That reads and writes past a heap buffer and
//! killed the whole app with 0xc0000005. Upstream fixed it in sherpa-onnx #3628 (1.13.x), which no
//! sherpa-rs release ships. Here the segmentation model runs through `ort`, sherpa-onnx only computes
//! speaker embeddings (plain C API), and the labelling below clamps `k` to the number of clusters.
//! Output is otherwise identical to sherpa-onnx's (verified on a 10 min recording, 2 and 3 speakers).

use std::path::Path;

use anyhow::{anyhow, Result};
use ort::{session::Session, value::Tensor};
use sherpa_rs::sherpa_rs_sys as sys;

/// A contiguous time range attributed to one speaker cluster.
#[derive(Debug, Clone)]
pub struct SpeakerTurn {
    pub start: f64,
    pub end: f64,
    /// Cluster index (0-based).
    pub speaker: usize,
}

/// Speaker count when none is given. sherpa-rs turned `num_clusters: None` into 4 clusters (its
/// distance threshold was never used), so that is what "auto" has always meant here.
const AUTO_SPEAKERS: usize = 4;
const MIN_DURATION_ON: f32 = 0.3;
const MIN_DURATION_OFF: f32 = 0.5;
/// A (chunk, local speaker) pair needs this many active frames to get an embedding.
const MIN_FRAMES: usize = 10;

/// Threads for diarisation: half the cores, so the rest of the app (and a meeting being recorded)
/// keeps running smoothly, and at most 12, past which it hardly gets faster. Used to be at most 4;
/// on a 20-core i7 265KF, 10 threads compare voices 1.8 times as fast (`embedding_layouts`).
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 12))
}

/// Share of the progress bar for finding speech (segmentation); comparing voices (embeddings) gets the
/// rest up to [`EMBED_END`], and grouping them the last percent. Measured on a 14 min recording with
/// 10 threads (`long_audio_repeated`, 56 s): finding speech 27 % of the time, comparing voices 73 %,
/// grouping well under 1 % (it grows with the square of the length, so it gets a little room).
const SEGMENT_SHARE: i32 = 27;
const EMBED_END: i32 = 99;

/// Overall progress 0–100, passed on only when the whole percent changes.
struct Percent<'a> {
    emit: &'a dyn Fn(i32),
    last: std::cell::Cell<i32>,
}

impl<'a> Percent<'a> {
    fn new(emit: &'a dyn Fn(i32)) -> Self {
        emit(0);
        Self { emit, last: std::cell::Cell::new(0) }
    }
    /// `done` of `total` steps within the span `from..to`. True when the percent changed.
    fn step(&self, from: i32, to: i32, done: usize, total: usize) -> bool {
        let p = from + ((to - from) as f64 * done as f64 / total.max(1) as f64) as i32;
        let p = p.clamp(0, 100);
        if p == self.last.get() {
            return false;
        }
        self.last.set(p);
        (self.emit)(p);
        true
    }
}

/// "13 600": thousands separated by a no-break space, as in Swedish.
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('\u{a0}');
        }
        out.push(c);
    }
    out
}

/// Run diarisation over 16 kHz mono `samples`.
///
/// `num_speakers` forces a fixed speaker count when `Some`; `None` uses [`AUTO_SPEAKERS`]. The
/// pyannote segmentation + embedding ONNX models come from [`crate::models`]. `percent` gets the
/// progress of this pass alone, from 0 to 100.
pub fn diarize(
    segmentation_model: &Path,
    embedding_model: &Path,
    samples: &[f32],
    num_speakers: Option<usize>,
    progress: &dyn Fn(&str),
    percent: &dyn Fn(i32),
) -> Result<Vec<SpeakerTurn>> {
    analyze(segmentation_model, embedding_model, samples, progress, percent)?.turns(num_speakers)
}

/// What diarisation learns about a recording before it is told how many speakers there are: where
/// each window's local speakers talk, which of them got a voice print, and in what order those voice
/// prints merge (the complete-linkage dendrogram). Any speaker count can then be cut from it in
/// milliseconds, without the audio. It holds no audio and no voice prints, only speech activity and
/// merge order, so it can be kept on disk ([`cache`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Voices {
    meta: Meta,
    /// Per window: frames × local speakers.
    labels: Vec<Grid>,
    /// The (window, local speaker) pairs that got a voice print, in order.
    pairs: Vec<(usize, usize)>,
    /// `pairs.len() - 1` merges `(a, b, height)` between pair indices, lowest first.
    merges: Vec<(usize, usize, f32)>,
    /// Length of the audio in samples.
    samples: usize,
}

/// Find speech and compare voices in 16 kHz mono `samples`: the slow part of diarisation.
pub fn analyze(
    segmentation_model: &Path,
    embedding_model: &Path,
    samples: &[f32],
    progress: &dyn Fn(&str),
    percent: &dyn Fn(i32),
) -> Result<Voices> {
    for (p, what) in [(segmentation_model, "segmenterings"), (embedding_model, "embedding")] {
        if !p.exists() {
            return Err(anyhow!("diariserings-{what}modellen saknas: {}", p.display()));
        }
    }

    crate::work::check()?;
    progress("Förbereder talaruppdelningen…");
    let pct = Percent::new(percent);
    let mut segmenter = Segmenter::load(segmentation_model)?;

    progress("Identifierar talare: hittar tal i ljudet…");
    let labels = segmenter.run(samples, &mut |done, total| {
        pct.step(0, SEGMENT_SHARE, done, total);
    })?;
    let meta = segmenter.meta;
    drop(segmenter);
    let voices = if labels.len() == 1 {
        // One window: the segmentation model's local speakers are the answer, no clustering.
        Voices { meta, labels, pairs: Vec::new(), merges: Vec::new(), samples: samples.len() }
    } else {
        if speakers_per_frame(&meta, &labels).iter().all(|&k| k == 0) {
            return Err(anyhow!("diariseringen hittade inga talare"));
        }
        let todo = chunk_speaker_ranges(&meta, &labels);
        let total = todo.len();
        let compare = |done: usize| {
            progress(&format!(
                "Identifierar talare: jämför röster, {} av {} ljudavsnitt",
                thousands(done),
                thousands(total)
            ))
        };
        compare(0);
        let embedded = embed_all(embedding_model, samples, &todo, meta.sample_rate, &mut |done| {
            if pct.step(SEGMENT_SHARE, EMBED_END, done, total) {
                compare(done);
            }
        })?;
        let (pairs, embeddings): (Vec<_>, Vec<_>) =
            todo.into_iter().zip(embedded).filter_map(|((pair, _), e)| Some((pair, e?))).unzip();
        if embeddings.is_empty() {
            return Err(anyhow!("diariseringen hittade inga talare"));
        }
        crate::work::check()?;
        progress("Identifierar talare: grupperar rösterna…");
        let merges = linkage(embeddings);
        Voices { meta, labels, pairs, merges, samples: samples.len() }
    };
    pct.step(0, 100, 1, 1);
    Ok(voices)
}

impl Voices {
    /// Speaker turns for `num_speakers` speakers (`None`: [`AUTO_SPEAKERS`]).
    pub fn turns(&self, num_speakers: Option<usize>) -> Result<Vec<SpeakerTurn>> {
        crate::work::check()?;
        let meta = &self.meta;
        let frames = if self.labels.len() == 1 {
            segments(&self.labels[0])
        } else {
            let per_frame = speakers_per_frame(meta, &self.labels);
            let clusters = cut(self.pairs.len(), &self.merges, num_speakers.unwrap_or(AUTO_SPEAKERS));
            let count = speaker_count(meta, &self.labels, &self.pairs, &clusters, self.samples);
            segments(&finalize(&count, &per_frame))
        };
        let scale = meta.receptive_field_shift as f32 / meta.sample_rate as f32;
        let offset = (0.5 * meta.receptive_field_size as f64 / meta.sample_rate as f64) as f32;
        let mut turns: Vec<SpeakerTurn> = frames
            .into_iter()
            .map(|(start, end, speaker)| {
                let (start, end) = (start as f32 * scale + offset, end as f32 * scale + offset);
                (start, end, speaker)
            })
            .collect::<Vec<_>>()
            .chunk_by(|a, b| a.2 == b.2)
            .flat_map(merge_gaps)
            .filter(|&(s, e, _)| e - s > MIN_DURATION_ON)
            .map(|(s, e, speaker)| SpeakerTurn { start: s as f64, end: e as f64, speaker })
            .collect();
        if turns.is_empty() {
            return Err(anyhow!("diariseringen hittade inga talare"));
        }
        turns.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
        Ok(turns)
    }
}

/// Row-major 0/1 matrix, `rows` frames × `cols` speakers.
#[derive(Debug, Clone, PartialEq)]
struct Grid {
    rows: usize,
    cols: usize,
    data: Vec<u8>,
}

impl Grid {
    fn zeros(rows: usize, cols: usize) -> Self {
        Self { rows, cols, data: vec![0; rows * cols] }
    }
    fn at(&self, r: usize, c: usize) -> u8 {
        self.data[r * self.cols + c]
    }
    fn row(&self, r: usize) -> &[u8] {
        &self.data[r * self.cols..(r + 1) * self.cols]
    }
}

/// The segmentation model's custom metadata (as read by sherpa-onnx).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Meta {
    sample_rate: i32,
    window_size: usize,
    window_shift: usize,
    receptive_field_size: i32,
    receptive_field_shift: usize,
    num_speakers: usize,
}

struct Segmenter {
    session: Session,
    meta: Meta,
    /// Powerset class -> per-speaker activity (`num_classes` × `num_speakers`).
    powerset: Grid,
}

impl Segmenter {
    fn load(path: &Path) -> Result<Self> {
        let session = Session::builder()?
            .with_independent_thread_pool()
            .map_err(|e| anyhow!("{e}"))?
            .with_intra_threads(threads())
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(path)
            .map_err(|e| anyhow!("kunde inte initiera diariseringen: {e}"))?;
        let md = session.metadata()?;
        let get = |key: &str| -> Result<i32> {
            md.custom(key)
                .and_then(|v| v.trim().parse().ok())
                .ok_or_else(|| anyhow!("segmenteringsmodellen saknar metadata '{key}'"))
        };
        let window_size = get("window_size")?;
        let meta = Meta {
            sample_rate: get("sample_rate")?,
            window_size: window_size as usize,
            window_shift: (0.1 * window_size as f64) as usize,
            receptive_field_size: get("receptive_field_size")?,
            receptive_field_shift: get("receptive_field_shift")? as usize,
            num_speakers: get("num_speakers")? as usize,
        };
        let powerset = powerset(get("num_classes")? as usize, meta.num_speakers, get("powerset_max_classes")?)?;
        drop(md);
        Ok(Self { session, meta, powerset })
    }

    /// Per-window speaker activity (frames × local speakers) for 10 s windows every 1 s; the last
    /// partial window is zero-padded. `done(windows done, windows)` after each window.
    fn run(&mut self, samples: &[f32], done: &mut dyn FnMut(usize, usize)) -> Result<Vec<Grid>> {
        let (n, ws, shift) = (samples.len(), self.meta.window_size, self.meta.window_shift);
        if n == 0 {
            return Err(anyhow!("diariseringen fick inget ljud"));
        }
        let mut starts: Vec<usize> =
            if n <= ws { vec![0] } else { (0..=(n - ws) / shift).map(|i| i * shift).collect() };
        if n > ws && !(n - ws).is_multiple_of(shift) {
            starts.push(starts.len() * shift);
        }
        let total = starts.len();
        let mut out = Vec::with_capacity(total);
        let mut window = vec![0f32; ws];
        for start in starts {
            crate::work::check()?;
            let src = &samples[start..(start + ws).min(n)];
            window.fill(0.0);
            window[..src.len()].copy_from_slice(src);
            let input = Tensor::from_array(([1usize, 1, ws], window.clone()))?;
            let outputs = self.session.run(ort::inputs![input])?;
            let (shape, scores) = outputs[0].try_extract_tensor::<f32>()?;
            let (frames, classes) = (shape[1] as usize, shape[2] as usize);
            let mut grid = Grid::zeros(frames, self.powerset.cols);
            for f in 0..frames {
                let row = &scores[f * classes..(f + 1) * classes];
                // First maximum wins, like Eigen's maxCoeff.
                let best = (1..classes).fold(0, |b, c| if row[c] > row[b] { c } else { b });
                grid.data[f * grid.cols..(f + 1) * grid.cols].copy_from_slice(self.powerset.row(best));
            }
            out.push(grid);
            done(out.len(), total);
        }
        Ok(out)
    }
}

/// pyannote powerset mapping: class 0 = silence, then each single speaker, then each pair.
fn powerset(num_classes: usize, num_speakers: usize, max_classes: i32) -> Result<Grid> {
    let mut m = Grid::zeros(num_classes, num_speakers);
    let mut k = 1;
    let mut set = |k: usize, j: usize| -> Result<()> {
        *m.data.get_mut(k * num_speakers + j).ok_or_else(|| anyhow!("ogiltig segmenteringsmodell"))? = 1;
        Ok(())
    };
    for i in 1..=max_classes {
        match i {
            1 => {
                for j in 0..num_speakers {
                    set(k, j)?;
                    k += 1;
                }
            }
            2 => {
                for j in 0..num_speakers {
                    for l in j + 1..num_speakers {
                        set(k, j)?;
                        set(k, l)?;
                        k += 1;
                    }
                }
            }
            _ => return Err(anyhow!("segmenteringsmodellen stöds inte (powerset_max_classes = {max_classes})")),
        }
    }
    Ok(m)
}

/// Global frame count covered by all windows, and the first global frame of window `i`
/// (float arithmetic as in sherpa-onnx so frame alignment matches it exactly).
fn frame_layout(meta: &Meta, num_chunks: usize) -> (usize, impl Fn(usize) -> usize + '_) {
    let total = (meta.window_size + (num_chunks - 1) * meta.window_shift) / meta.receptive_field_shift + 1;
    let start = move |i: usize| {
        ((i as f32 * meta.window_shift as f32 / meta.receptive_field_shift as f32) as f64 + 0.5) as usize
    };
    (total, start)
}

/// Rounded average number of active speakers per global frame.
fn speakers_per_frame(meta: &Meta, labels: &[Grid]) -> Vec<usize> {
    let (total, start) = frame_layout(meta, labels.len());
    let mut count = vec![0f32; total];
    let mut weight = vec![0f32; total];
    for (i, l) in labels.iter().enumerate() {
        for f in 0..l.rows {
            let Some(g) = count.get_mut(start(i) + f) else { break };
            *g += l.row(f).iter().map(|&x| x as f32).sum::<f32>();
            weight[start(i) + f] += 1.0;
        }
    }
    count.iter().zip(&weight).map(|(c, w)| (c / (w + 1e-12) + 0.5) as usize).collect()
}

/// For every (window, local speaker) with enough single-speaker frames: the sample ranges where that
/// speaker talks alone. Overlapped frames are excluded so embeddings stay clean.
/// `(window, local speaker)` and the sample ranges where that speaker talks alone.
type SpeakerRanges = ((usize, usize), Vec<(i64, i64)>);

fn chunk_speaker_ranges(meta: &Meta, labels: &[Grid]) -> Vec<SpeakerRanges> {
    let mut out = Vec::new();
    for (chunk, l) in labels.iter().enumerate() {
        let offset = (chunk * meta.window_shift) as f32;
        let to_sample = |frame: usize| (frame as f32 / l.rows as f32 * meta.window_size as f32 + offset) as i64;
        let alone = |f: usize, s: usize| l.at(f, s) == 1 && l.row(f).iter().map(|&x| x as u32).sum::<u32>() < 2;
        for s in 0..l.cols {
            if (0..l.rows).filter(|&f| alone(f, s)).count() < MIN_FRAMES {
                continue;
            }
            let mut ranges = Vec::new();
            let mut since = None;
            for f in 0..l.rows {
                match (alone(f, s), since) {
                    (true, None) => since = Some(f),
                    (false, Some(b)) => {
                        ranges.push((to_sample(b), to_sample(f)));
                        since = None;
                    }
                    _ => {}
                }
            }
            if let Some(b) = since {
                ranges.push((to_sample(b), to_sample(l.rows - 1)));
            }
            out.push(((chunk, s), ranges));
        }
    }
    out
}

/// Extractors for the voice comparisons and threads for each: two sharing [`threads`] when there are
/// four or more. Measured on 300 comparisons (`embedding_layouts`): what counts is the total number
/// of threads, and two extractors do a little better than one (2×5 in 9.4 s, 1×8 in 10.7 s, 1×4 in
/// 16.8 s). Many single-threaded extractors do worse (8×1 in 15.1 s): they compete for the cache.
/// Every layout gives the same voice prints, bit for bit.
fn embed_layout() -> (usize, usize) {
    let n = threads();
    if n >= 4 {
        (2, n / 2)
    } else {
        (1, n)
    }
}

/// A voice print for each `todo` pair, in order (`None` when it got none), computed in parallel by
/// the extractors of [`embed_layout`]. `done(n)` after each of them, on this thread, which also checks for a
/// cancel or pause: a paused job stops the workers within a few comparisons, since they can only
/// run a little ahead of what this thread has taken in.
fn embed_all(
    model: &Path,
    samples: &[f32],
    todo: &[SpeakerRanges],
    sample_rate: i32,
    done: &mut dyn FnMut(usize),
) -> Result<Vec<Option<Vec<f32>>>> {
    let (workers, threads) = embed_layout();
    embed_with(model, samples, todo, sample_rate, workers, threads, done)
}

fn embed_with(
    model: &Path,
    samples: &[f32],
    todo: &[SpeakerRanges],
    sample_rate: i32,
    workers: usize,
    threads: usize,
    done: &mut dyn FnMut(usize),
) -> Result<Vec<Option<Vec<f32>>>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let workers = workers.min(todo.len()).max(1);
    // Loaded here, one after the other, so a model that fails to load fails before anything starts.
    let embedders = (0..workers).map(|_| Embedder::load(model, threads)).collect::<Result<Vec<_>>>()?;
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<Vec<f32>>> = vec![None; todo.len()];
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, Result<Option<Vec<f32>>>)>(workers * 2);
        for mut embedder in embedders {
            let (tx, next) = (tx.clone(), &next);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((_, ranges)) = todo.get(i) else { break };
                // A closed channel means the job stopped: leave the rest.
                if tx.send((i, embedder.compute(samples, ranges, sample_rate))).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        let mut received = 0;
        let result = loop {
            let Ok((i, embedding)) = rx.recv() else { break Ok(()) };
            match embedding.and_then(|e| {
                out[i] = e;
                received += 1;
                done(received);
                crate::work::check()
            }) {
                Ok(()) => {}
                Err(e) => break Err(e),
            }
        };
        // Dropping the receiver makes every waiting worker give up, so the scope can end.
        drop(rx);
        result
    })?;
    Ok(out)
}

/// sherpa-onnx's speaker-embedding extractor (same model and provider as its diarizer).
struct Embedder {
    ptr: *const sys::SherpaOnnxSpeakerEmbeddingExtractor,
    dim: usize,
}

// SAFETY: the extractor is a heap object holding an ONNX Runtime session, which may be used from any
// thread; each `Embedder` is owned and used by one thread at a time.
unsafe impl Send for Embedder {}

impl Embedder {
    fn load(model: &Path, threads: usize) -> Result<Self> {
        let model = std::ffi::CString::new(model.to_str().ok_or_else(|| anyhow!("ogiltig sökväg"))?)?;
        let provider = std::ffi::CString::new("cpu")?;
        let config = sys::SherpaOnnxSpeakerEmbeddingExtractorConfig {
            model: model.as_ptr(),
            num_threads: threads as i32,
            debug: 0,
            provider: provider.as_ptr(),
        };
        // SAFETY: the config's strings outlive the call; sherpa copies what it keeps.
        let ptr = unsafe { sys::SherpaOnnxCreateSpeakerEmbeddingExtractor(&config) };
        if ptr.is_null() {
            return Err(anyhow!("kunde inte initiera diariseringen: embeddingmodellen kunde inte laddas"));
        }
        let dim = unsafe { sys::SherpaOnnxSpeakerEmbeddingExtractorDim(ptr) }.max(0) as usize;
        Ok(Self { ptr, dim })
    }

    /// Embedding of the concatenated `ranges`; `None` when too short or the model returns NaN.
    fn compute(&mut self, samples: &[f32], ranges: &[(i64, i64)], sample_rate: i32) -> Result<Option<Vec<f32>>> {
        let n = samples.len() as i64;
        // SAFETY: every pointer passed is valid for the call; stream and embedding are freed here.
        unsafe {
            let stream = sys::SherpaOnnxSpeakerEmbeddingExtractorCreateStream(self.ptr);
            if stream.is_null() {
                return Err(anyhow!("diariseringen misslyckades: kunde inte skapa embeddingström"));
            }
            for &(a, b) in ranges {
                let (a, b) = (a.clamp(0, n), b.min(n));
                if b > a {
                    let part = &samples[a as usize..b as usize];
                    sys::SherpaOnnxOnlineStreamAcceptWaveform(stream, sample_rate, part.as_ptr(), part.len() as i32);
                }
            }
            sys::SherpaOnnxOnlineStreamInputFinished(stream);
            let mut out = None;
            if sys::SherpaOnnxSpeakerEmbeddingExtractorIsReady(self.ptr, stream) != 0 {
                let e = sys::SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding(self.ptr, stream);
                if !e.is_null() {
                    let v = std::slice::from_raw_parts(e, self.dim).to_vec();
                    sys::SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding(e);
                    if v.iter().all(|x| !x.is_nan()) {
                        out = Some(v);
                    }
                }
            }
            sys::SherpaOnnxDestroyOnlineStream(stream);
            Ok(out)
        }
    }
}

impl Drop for Embedder {
    fn drop(&mut self) {
        // SAFETY: created in `load`, destroyed once.
        unsafe { sys::SherpaOnnxDestroySpeakerEmbeddingExtractor(self.ptr) }
    }
}

/// The complete-linkage dendrogram of `embeddings` on cosine distance: `n - 1` merges between
/// embedding indices, lowest first. Cutting it at any count is then [`cut`].
fn linkage(mut embeddings: Vec<Vec<f32>>) -> Vec<(usize, usize, f32)> {
    let n = embeddings.len();
    if n <= 1 {
        return Vec::new();
    }
    for e in &mut embeddings {
        let norm2: f32 = e.iter().map(|x| x * x).sum();
        if norm2 > 0.0 {
            let norm = norm2.sqrt();
            e.iter_mut().for_each(|x| *x /= norm);
        }
    }
    let mut dist = Vec::with_capacity(n * (n - 1) / 2);
    for i in 0..n {
        for j in i + 1..n {
            let dot: f32 = embeddings[i].iter().zip(&embeddings[j]).map(|(a, b)| a * b).sum();
            dist.push((1.0 - dot as f64).max(0.0) as f32);
        }
    }
    drop(embeddings);
    let mut merges = complete_linkage(n, dist);
    merges.sort_by(|a, b| a.2.total_cmp(&b.2));
    merges
}

/// Cluster labels for `n` observations cut from `merges` (lowest first) into `k` clusters (fewer
/// only when there are fewer observations). Labels are numbered by first appearance.
fn cut(n: usize, merges: &[(usize, usize, f32)], k: usize) -> Vec<usize> {
    if n <= 1 {
        return vec![0; n];
    }
    let steps = n - k.clamp(1, n);
    let mut parent: Vec<usize> = (0..n).collect();
    fn root(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    for &(a, b, _) in &merges[..steps] {
        let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
        parent[ra] = rb;
    }
    let mut label_of = std::collections::HashMap::new();
    (0..n)
        .map(|i| {
            let r = root(&mut parent, i);
            let next = label_of.len();
            *label_of.entry(r).or_insert(next)
        })
        .collect()
}

/// Complete-linkage agglomerative clustering on cosine distance into `k` clusters.
#[cfg(test)]
fn cluster(embeddings: Vec<Vec<f32>>, k: usize) -> Vec<usize> {
    let n = embeddings.len();
    cut(n, &linkage(embeddings), k)
}

/// Nearest-neighbour-chain complete linkage (as fastcluster's `NN_chain_core`). `dist` is the
/// condensed upper triangle. Returns `n - 1` merges `(a, b, height)` between observation indices.
fn complete_linkage(n: usize, mut dist: Vec<f32>) -> Vec<(usize, usize, f32)> {
    let idx = |i: usize, j: usize| {
        let (i, j) = if i < j { (i, j) } else { (j, i) };
        i * n - i * (i + 1) / 2 + (j - i - 1)
    };
    let mut active: Vec<usize> = (0..n).collect();
    let mut chain: Vec<usize> = Vec::new();
    let mut merges = Vec::with_capacity(n - 1);
    while active.len() > 1 {
        if chain.is_empty() {
            chain.push(active[0]);
        }
        let (a, b, h) = loop {
            let a = chain[chain.len() - 1];
            let prev = (chain.len() >= 2).then(|| chain[chain.len() - 2]);
            let (mut b, mut best) = prev.map_or((usize::MAX, f32::INFINITY), |p| (p, dist[idx(a, p)]));
            for &x in &active {
                if x != a && dist[idx(a, x)] < best {
                    best = dist[idx(a, x)];
                    b = x;
                }
            }
            if Some(b) == prev {
                chain.truncate(chain.len() - 2);
                break (a, b, best);
            }
            chain.push(b);
        };
        // The merged cluster lives on in slot `hi`; complete linkage keeps the larger distance.
        let (lo, hi) = (a.min(b), a.max(b));
        active.retain(|&x| x != lo);
        for &x in &active {
            if x != hi {
                dist[idx(hi, x)] = dist[idx(hi, x)].max(dist[idx(lo, x)]);
            }
        }
        merges.push((lo, hi, h));
    }
    merges
}

/// Per global frame and cluster: in how many overlapping windows that cluster is active.
fn speaker_count(meta: &Meta, labels: &[Grid], pairs: &[(usize, usize)], clusters: &[usize], n: usize) -> Grid {
    let k = clusters.iter().max().map_or(1, |m| m + 1);
    let (total, start) = frame_layout(meta, labels.len());
    let mut count = vec![0u32; total * k];
    let mut chunk_pairs = pairs.iter().zip(clusters).peekable();
    let mut active = vec![0u8; k];
    for (i, l) in labels.iter().enumerate() {
        let mine: Vec<(usize, usize)> =
            std::iter::from_fn(|| chunk_pairs.next_if(|((c, _), _)| *c == i).map(|((_, s), &m)| (*s, m))).collect();
        for f in 0..l.rows {
            let g = start(i) + f;
            if g >= total {
                break;
            }
            active.fill(0);
            for &(s, m) in &mine {
                active[m] |= l.at(f, s);
            }
            for m in 0..k {
                count[g * k + m] += active[m] as u32;
            }
        }
    }
    // Drop frames that only cover the zero padding of the last window.
    let ws = meta.window_size;
    let rows = if n > ws && !(n - ws).is_multiple_of(meta.window_shift) {
        (n / meta.receptive_field_shift + 1).min(total)
    } else {
        total
    };
    count.truncate(rows * k);
    Grid { rows, cols: k, data: count.into_iter().map(|c| c.min(u8::MAX as u32) as u8).collect() }
}

/// Mark the `per_frame[i]` most active clusters in each frame. `k` is clamped to the cluster count —
/// the sherpa-onnx 1.12.9 crash was exactly this case (2 overlapping speakers, 1 cluster).
fn finalize(count: &Grid, per_frame: &[usize]) -> Grid {
    let mut out = Grid::zeros(count.rows, count.cols);
    let mut order: Vec<usize> = Vec::with_capacity(count.cols);
    for i in 0..count.rows {
        let k = per_frame.get(i).copied().unwrap_or(0).min(count.cols);
        if k == 0 {
            continue;
        }
        let row = count.row(i);
        order.clear();
        order.extend(0..count.cols);
        // Ties keep the lower cluster index.
        order.sort_by(|&a, &b| row[b].cmp(&row[a]));
        for &m in &order[..k] {
            out.data[i * count.cols + m] = 1;
        }
    }
    out
}

/// Active runs per speaker column as `(start_frame, end_frame, speaker)`, speaker-major.
fn segments(labels: &Grid) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    if labels.rows == 0 {
        return out;
    }
    for s in 0..labels.cols {
        let mut since = (labels.at(0, s) > 0).then_some(0);
        for f in 1..labels.rows {
            match (labels.at(f, s) > 0, since) {
                (false, Some(b)) => {
                    out.push((b, f, s));
                    since = None;
                }
                (true, None) => since = Some(f),
                _ => {}
            }
        }
        if let Some(b) = since {
            out.push((b, labels.rows - 1, s));
        }
    }
    out
}

/// Join one speaker's consecutive turns separated by a gap of at most [`MIN_DURATION_OFF`].
fn merge_gaps(turns: &[(f32, f32, usize)]) -> Vec<(f32, f32, usize)> {
    let mut out: Vec<(f32, f32, usize)> = Vec::with_capacity(turns.len());
    for &t in turns {
        match out.last_mut() {
            Some(last) if last.1 < t.0 && last.1 + MIN_DURATION_OFF >= t.0 => last.1 = t.1,
            _ => out.push(t),
        }
    }
    out
}

/// [`Voices`] kept on disk, so a new speaker count for a recording that was diarised before takes
/// seconds, also after a restart. Keyed by the recording (path, size, time of change) and the two
/// models; the [`KEEP`](cache::KEEP) most recently used are kept, a few megabytes each for two hours.
/// Holds no audio, text or voice prints: only when speech is heard and in which order voices merge.
pub mod cache {
    use super::{Grid, Meta, Voices};
    use anyhow::{anyhow, ensure, Result};
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    pub const KEEP: usize = 12;
    const MAGIC: &[u8; 8] = b"AVSKVOX1";

    /// What the voices were computed from; `None` when a file is missing.
    fn key(audio: &Path, models: [&Path; 2]) -> Option<String> {
        let stamp = |p: &Path| -> Option<String> {
            let m = std::fs::metadata(p).ok()?;
            let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
            Some(format!("{}|{}|{t}", p.display(), m.len()))
        };
        Some([stamp(audio)?, stamp(models[0])?, stamp(models[1])?].join("\n"))
    }

    fn file(dir: &Path, key: &str) -> PathBuf {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        dir.join(format!("{:016x}.voices", h.finish()))
    }

    /// The voices of `audio`, if they were stored and neither it nor the models changed since.
    pub fn load(dir: &Path, audio: &Path, models: [&Path; 2]) -> Option<Voices> {
        let key = key(audio, models)?;
        let path = file(dir, &key);
        let voices = from_bytes(&std::fs::read(&path).ok()?, &key).ok()?;
        // Recently used: pruned last.
        let _ = std::fs::File::options().write(true).open(&path).and_then(|f| f.set_modified(SystemTime::now()));
        Some(voices)
    }

    /// Keep `voices` for `audio`. Best effort: a failure only means the next new count is slower.
    pub fn store(dir: &Path, audio: &Path, models: [&Path; 2], voices: &Voices) {
        let Some(key) = key(audio, models) else { return };
        let path = file(dir, &key);
        let tmp = path.with_extension("tmp");
        let saved = std::fs::create_dir_all(dir)
            .and_then(|_| std::fs::write(&tmp, to_bytes(voices, &key)))
            .and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = saved {
            eprintln!("AVskrift: talarunderlaget sparades inte ({e})");
            let _ = std::fs::remove_file(&tmp);
        }
        prune(dir, KEEP);
    }

    fn prune(dir: &Path, keep: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "voices"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        files.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (_, p) in files.into_iter().skip(keep) {
            let _ = std::fs::remove_file(p);
        }
    }

    fn put(b: &mut Vec<u8>, n: usize) {
        b.extend_from_slice(&(n as u32).to_le_bytes());
    }

    fn to_bytes(v: &Voices, key: &str) -> Vec<u8> {
        let mut b = MAGIC.to_vec();
        put(&mut b, key.len());
        b.extend_from_slice(key.as_bytes());
        let m = &v.meta;
        b.extend_from_slice(&m.sample_rate.to_le_bytes());
        b.extend_from_slice(&m.receptive_field_size.to_le_bytes());
        for n in [m.window_size, m.window_shift, m.receptive_field_shift, m.num_speakers] {
            put(&mut b, n);
        }
        b.extend_from_slice(&(v.samples as u64).to_le_bytes());
        put(&mut b, v.labels.len());
        for g in &v.labels {
            put(&mut b, g.rows);
            put(&mut b, g.cols);
            // Activity is 0 or 1: eight cells to a byte.
            let mut bits = vec![0u8; g.data.len().div_ceil(8)];
            for (i, &x) in g.data.iter().enumerate() {
                bits[i / 8] |= (x & 1) << (i % 8);
            }
            b.extend_from_slice(&bits);
        }
        put(&mut b, v.pairs.len());
        for &(c, s) in &v.pairs {
            put(&mut b, c);
            put(&mut b, s);
        }
        put(&mut b, v.merges.len());
        for &(a, c, h) in &v.merges {
            put(&mut b, a);
            put(&mut b, c);
            b.extend_from_slice(&h.to_le_bytes());
        }
        b
    }

    struct Reader<'a>(&'a [u8]);

    impl Reader<'_> {
        fn take(&mut self, n: usize) -> Result<&[u8]> {
            ensure!(self.0.len() >= n, "talarunderlaget är ofullständigt");
            let (head, rest) = self.0.split_at(n);
            self.0 = rest;
            Ok(head)
        }
        fn u32(&mut self) -> Result<usize> {
            Ok(u32::from_le_bytes(self.take(4)?.try_into()?) as usize)
        }
        fn i32(&mut self) -> Result<i32> {
            Ok(i32::from_le_bytes(self.take(4)?.try_into()?))
        }
    }

    /// Read what [`to_bytes`] wrote for `key`, checking everything `Voices::turns` relies on.
    fn from_bytes(bytes: &[u8], key: &str) -> Result<Voices> {
        let bad = || anyhow!("ogiltigt talarunderlag");
        let mut r = Reader(bytes);
        ensure!(r.take(8)? == MAGIC, "okänt talarunderlag");
        let len = r.u32()?;
        ensure!(r.take(len)? == key.as_bytes(), "talarunderlaget gäller en annan inspelning");
        let (sample_rate, receptive_field_size) = (r.i32()?, r.i32()?);
        let meta = Meta {
            sample_rate,
            receptive_field_size,
            window_size: r.u32()?,
            window_shift: r.u32()?,
            receptive_field_shift: r.u32()?,
            num_speakers: r.u32()?,
        };
        if meta.sample_rate <= 0 || meta.window_size == 0 || meta.window_shift == 0 || meta.receptive_field_shift == 0 {
            return Err(bad());
        }
        let samples = u64::from_le_bytes(r.take(8)?.try_into()?) as usize;
        let windows = r.u32()?;
        if windows == 0 || windows > bytes.len() {
            return Err(bad());
        }
        let mut labels = Vec::with_capacity(windows);
        for _ in 0..windows {
            let (rows, cols) = (r.u32()?, r.u32()?);
            let cells = rows.checked_mul(cols).filter(|&c| c > 0 && c <= 8 * bytes.len()).ok_or_else(bad)?;
            let bits = r.take(cells.div_ceil(8))?;
            let data = (0..cells).map(|i| (bits[i / 8] >> (i % 8)) & 1).collect();
            labels.push(Grid { rows, cols, data });
        }
        let n = r.u32()?;
        if n > bytes.len() {
            return Err(bad());
        }
        let mut pairs: Vec<(usize, usize)> = Vec::with_capacity(n);
        for _ in 0..n {
            let (c, s) = (r.u32()?, r.u32()?);
            // In window order, as `speaker_count` walks them.
            let fits = labels.get(c).is_some_and(|g| s < g.cols) && pairs.last().is_none_or(|&(p, _)| p <= c);
            if !fits {
                return Err(bad());
            }
            pairs.push((c, s));
        }
        let m = r.u32()?;
        if m != n.saturating_sub(1) {
            return Err(bad());
        }
        let mut merges = Vec::with_capacity(m);
        for _ in 0..m {
            let (a, c) = (r.u32()?, r.u32()?);
            let h = f32::from_le_bytes(r.take(4)?.try_into()?);
            if a >= n || c >= n {
                return Err(bad());
            }
            merges.push((a, c, h));
        }
        if !r.0.is_empty() {
            return Err(bad());
        }
        Ok(Voices { meta, labels, pairs, merges, samples })
    }

    #[cfg(test)]
    mod tests {
        use super::super::tests::{overlapping_windows, META};
        use super::super::{chunk_speaker_ranges, linkage, SpeakerTurn};
        use super::*;

        fn voices() -> Voices {
            let labels = overlapping_windows(12);
            let pairs: Vec<(usize, usize)> = chunk_speaker_ranges(&META, &labels).into_iter().map(|(p, _)| p).collect();
            // Voice prints: local speaker 0 points one way, 1 another.
            let embeddings = pairs.iter().map(|&(c, s)| vec![1.0 - s as f32, s as f32, c as f32 * 0.001]).collect();
            let merges = linkage(embeddings);
            Voices { meta: META, labels, pairs, merges, samples: META.window_size + 11 * META.window_shift + 5000 }
        }

        fn spans(turns: &[SpeakerTurn]) -> Vec<(f64, f64, usize)> {
            turns.iter().map(|t| (t.start, t.end, t.speaker)).collect()
        }

        #[test]
        fn stored_voices_give_the_same_speakers_for_every_count() {
            let v = voices();
            let bytes = to_bytes(&v, "inspelning");
            let back = from_bytes(&bytes, "inspelning").unwrap();
            assert_eq!(back, v);
            for k in [None, Some(1), Some(2), Some(9)] {
                assert_eq!(spans(&v.turns(k).unwrap()), spans(&back.turns(k).unwrap()), "{k:?}");
            }
            assert_eq!(v.turns(Some(2)).unwrap().iter().map(|t| t.speaker).max(), Some(1), "two voices split in two");
            assert!(bytes.len() < 12 * 589 * 3 / 4, "activity is packed into bits ({} bytes)", bytes.len());
        }

        #[test]
        fn voices_for_another_recording_or_a_damaged_file_are_not_used() {
            let bytes = to_bytes(&voices(), "inspelning");
            assert!(from_bytes(&bytes, "en annan").is_err());
            for cut in [0, 7, 40, bytes.len() / 2, bytes.len() - 1] {
                assert!(from_bytes(&bytes[..cut], "inspelning").is_err(), "cut at {cut}");
            }
            let mut longer = bytes.clone();
            longer.push(0);
            assert!(from_bytes(&longer, "inspelning").is_err());
        }

        #[test]
        fn the_cache_follows_the_recording_and_keeps_the_newest() {
            let dir = std::env::temp_dir().join(format!("avskrift-voices-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (audio, seg, emb) = (dir.join("a.wav"), dir.join("seg.onnx"), dir.join("emb.onnx"));
            for p in [&audio, &seg, &emb] {
                std::fs::write(p, b"x").unwrap();
            }
            let store_dir = dir.join("voices");
            assert!(load(&store_dir, &audio, [&seg, &emb]).is_none());
            store(&store_dir, &audio, [&seg, &emb], &voices());
            assert_eq!(load(&store_dir, &audio, [&seg, &emb]), Some(voices()));
            // A recording that changed is a different recording.
            std::fs::write(&audio, b"longer").unwrap();
            assert!(load(&store_dir, &audio, [&seg, &emb]).is_none());
            for i in 0..3 {
                std::fs::write(store_dir.join(format!("{i}.voices")), b"old").unwrap();
            }
            prune(&store_dir, 2);
            assert_eq!(std::fs::read_dir(&store_dir).unwrap().count(), 2);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // pyannote segmentation-3.0 as exported for sherpa-onnx.
    pub(super) const META: Meta = Meta {
        sample_rate: 16000,
        window_size: 160000,
        window_shift: 16000,
        receptive_field_size: 991,
        receptive_field_shift: 270,
        num_speakers: 3,
    };

    /// Windows where local speakers 0 and 1 overlap for a stretch, as in real conversation: speaker 0
    /// talks in global frames 0..300 + 59·chunks/2, speaker 1 from 250 + 59·chunks/2 on.
    pub(super) fn overlapping_windows(chunks: usize) -> Vec<Grid> {
        let (_, start) = frame_layout(&META, chunks);
        let middle = start(chunks / 2);
        (0..chunks)
            .map(|i| {
                let mut g = Grid::zeros(589, META.num_speakers);
                for f in 0..589 {
                    let global = start(i) + f;
                    if global < middle + 300 {
                        g.data[f * 3] = 1;
                    }
                    if global >= middle + 250 {
                        g.data[f * 3 + 1] = 1;
                    }
                }
                g
            })
            .collect()
    }

    /// Regression for the 0xc0000005 crash: frames with 2 active speakers but only 1 cluster.
    #[test]
    fn overlap_with_single_cluster() {
        let labels = overlapping_windows(12);
        let n = META.window_size + 11 * META.window_shift + 5000;
        let per_frame = speakers_per_frame(&META, &labels);
        assert!(per_frame.contains(&2), "the fixture must contain overlapped frames");
        let pairs: Vec<(usize, usize)> = chunk_speaker_ranges(&META, &labels).into_iter().map(|(p, _)| p).collect();
        assert!(pairs.iter().any(|p| p.1 == 1) && pairs.iter().any(|p| p.1 == 0));
        let clusters = vec![0; pairs.len()];
        let count = speaker_count(&META, &labels, &pairs, &clusters, n);
        assert_eq!(count.cols, 1);
        let fin = finalize(&count, &per_frame);
        assert!(fin.data.contains(&1));
        assert!(segments(&fin).iter().all(|&(_, _, s)| s == 0));
    }

    #[test]
    fn overlap_frames_are_excluded_from_embeddings() {
        let labels = overlapping_windows(1);
        let ranges = chunk_speaker_ranges(&META, &labels);
        let r0 = &ranges[0].1;
        let r1 = &ranges[1].1;
        // Speaker 0 alone in frames 0..250, speaker 1 alone in frames 300..589.
        assert_eq!(r0, &vec![(0, (250.0f32 / 589.0 * 160000.0) as i64)]);
        assert_eq!(r1[0].0, (300.0f32 / 589.0 * 160000.0) as i64);
    }

    #[test]
    fn clustering_fixed_count() {
        let a = vec![1.0, 0.0, 0.0];
        let a2 = vec![0.9, 0.1, 0.0];
        let b = vec![0.0, 1.0, 0.0];
        let b2 = vec![0.1, 0.9, 0.05];
        let c = vec![0.0, 0.0, 1.0];
        let all = vec![a.clone(), b.clone(), a2.clone(), c.clone(), b2.clone()];
        assert_eq!(cluster(all.clone(), 3), vec![0, 1, 0, 2, 1]);
        let two = cluster(all.clone(), 2);
        assert!(two[0] == two[2] && two[1] == two[4] && two.iter().max() == Some(&1));
        assert_eq!(cluster(all.clone(), 1), vec![0; 5]);
        // More speakers requested than embeddings: every embedding its own speaker.
        assert_eq!(cluster(vec![a.clone(), b.clone()], 4), vec![0, 1]);
        assert_eq!(cluster(vec![a.clone(), a2], 1), vec![0, 0]);
        assert_eq!(cluster(vec![a], 2), vec![0]);
    }

    #[test]
    fn complete_linkage_uses_farthest_member() {
        // Points on a line at 0, 1, 2.1, 10: single linkage would chain 0-1-2.1 at height 1.1,
        // complete linkage merges {0,1} with 2.1 at height 2.1.
        let p = [0.0f32, 1.0, 2.1, 10.0];
        let mut d = Vec::new();
        for i in 0..4 {
            for j in i + 1..4 {
                d.push((p[i] - p[j]).abs());
            }
        }
        let mut m = complete_linkage(4, d);
        m.sort_by(|a, b| a.2.total_cmp(&b.2));
        let h: Vec<f32> = m.iter().map(|x| x.2).collect();
        assert_eq!(h, vec![1.0, 2.1, 10.0]);
    }

    #[test]
    fn segment_runs_and_gap_merging() {
        let mut g = Grid::zeros(10, 2);
        for f in [0, 1, 2, 6, 7, 9] {
            g.data[f * 2] = 1;
        }
        assert_eq!(segments(&g), vec![(0, 3, 0), (6, 8, 0), (9, 9, 0)]);
        let turns = [(0.0, 1.0, 0), (1.4, 2.0, 0), (3.0, 4.0, 0)];
        assert_eq!(merge_gaps(&turns), vec![(0.0, 2.0, 0), (3.0, 4.0, 0)]);
    }

    #[test]
    fn progress_numbers() {
        assert_eq!(thousands(7), "7");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(4200), "4\u{a0}200");
        assert_eq!(thousands(13600), "13\u{a0}600");
        assert_eq!(thousands(1_234_567), "1\u{a0}234\u{a0}567");
        let seen = std::cell::RefCell::new(Vec::new());
        let emit = |p: i32| seen.borrow_mut().push(p);
        let pct = Percent::new(&emit);
        for done in 1..=1000 {
            pct.step(SEGMENT_SHARE, EMBED_END, done, 1000);
        }
        pct.step(0, 100, 1, 1);
        let seen = seen.into_inner();
        // Starts over at 0, one report per whole percent, ends at 100.
        assert_eq!(seen.first(), Some(&0));
        assert_eq!(seen[1], SEGMENT_SHARE);
        assert_eq!(seen.len(), 1 + (EMBED_END - SEGMENT_SHARE + 1) as usize + 1);
        assert_eq!(seen.last(), Some(&100));
    }

    #[test]
    fn powerset_mapping() {
        let m = powerset(7, 3, 2).unwrap();
        let rows: Vec<&[u8]> = (0..7).map(|r| m.row(r)).collect();
        assert_eq!(rows, vec![&[0, 0, 0][..], &[1, 0, 0], &[0, 1, 0], &[0, 0, 1], &[1, 1, 0], &[1, 0, 1], &[0, 1, 1]]);
    }

    /// Long-audio diarisation through the real models, repeated (the old sherpa-onnx path crashed
    /// intermittently here). `AVSKRIFT_DIARIZE_TEST_AUDIO` = a ~10 min 16 kHz speech file.
    #[test]
    #[ignore]
    fn long_audio_repeated() {
        let wav = std::path::PathBuf::from(std::env::var("AVSKRIFT_DIARIZE_TEST_AUDIO").unwrap());
        let audio = crate::audio::load(&wav).unwrap();
        let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/diarization");
        let (seg, emb) = (resources.join("segmentation.onnx"), resources.join("embedding.onnx"));
        let runs: usize = std::env::var("AVSKRIFT_DIARIZE_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
        // AVSKRIFT_DIARIZE_SPEAKERS="2,0,9" picks the counts (0 = don't know); AVSKRIFT_DIARIZE_DUMP=<dir>
        // writes each run's turns there, to compare two versions of the code.
        let counts: Vec<Option<usize>> = std::env::var("AVSKRIFT_DIARIZE_SPEAKERS").map_or_else(
            |_| vec![Some(1), None, Some(2)],
            |v| v.split(',').map(|n| n.trim().parse().ok().filter(|&n| n > 0)).collect(),
        );
        let dump = std::env::var("AVSKRIFT_DIARIZE_DUMP").ok().map(std::path::PathBuf::from);
        let spans = |turns: &[SpeakerTurn]| turns.iter().map(|t| (t.start, t.end, t.speaker)).collect::<Vec<_>>();
        let mut seen = std::collections::HashMap::new();
        for (i, speakers) in counts.iter().copied().cycle().take(runs.max(counts.len())).enumerate() {
            let t = std::time::Instant::now();
            // Time per stage (the text before ':' / ','), to check the progress bar's shares.
            let stage = std::cell::RefCell::new(String::new());
            let percents = std::cell::RefCell::new(Vec::new());
            let progress = |m: &str| {
                let name = m.split([',', '…']).next().unwrap_or(m).to_string();
                if *stage.borrow() != name {
                    println!("  {:>7.1?} {name}", t.elapsed());
                    *stage.borrow_mut() = name;
                }
            };
            let turns =
                diarize(&seg, &emb, &audio.samples, speakers, &progress, &|p| percents.borrow_mut().push(p)).unwrap();
            let percents = percents.into_inner();
            assert_eq!((percents.first(), percents.last()), (Some(&0), Some(&100)));
            assert!(percents.windows(2).all(|w| w[0] < w[1]), "progress only moves forward");
            let max = turns.iter().map(|t| t.speaker).max().unwrap();
            println!("run {i}: {speakers:?} -> {} turns, {} speakers, {:.1?}", turns.len(), max + 1, t.elapsed());
            if let Some(dir) = &dump {
                std::fs::create_dir_all(dir).unwrap();
                let lines: String =
                    turns.iter().map(|t| format!("{:.3} {:.3} {}\n", t.start, t.end, t.speaker)).collect();
                std::fs::write(dir.join(format!("turns-{}.txt", speakers.unwrap_or(0))), lines).unwrap();
            }
            assert!(turns.iter().all(|t| t.start < t.end && t.end <= audio.duration_s + 1.0));
            assert!(max < speakers.unwrap_or(AUTO_SPEAKERS));
            if let Some(before) = seen.insert(speakers, spans(&turns)) {
                assert_eq!(before, spans(&turns), "the same count gives the same speakers every time");
            }
        }

        // One analysis, kept on disk and read back, gives every count the speakers a full run gives.
        let t = std::time::Instant::now();
        let voices = analyze(&seg, &emb, &audio.samples, &|_| {}, &|_| {}).unwrap();
        let store = std::env::temp_dir().join(format!("avskrift-voices-long-{}", std::process::id()));
        cache::store(&store, &wav, [&seg, &emb], &voices);
        println!(
            "analysed once in {:.1?}, {} bytes kept",
            t.elapsed(),
            std::fs::read_dir(&store).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum::<u64>()
        );
        let t = std::time::Instant::now();
        let kept = cache::load(&store, &wav, [&seg, &emb]).expect("stored voices are found again");
        for (speakers, turns) in &seen {
            assert_eq!(&spans(&kept.turns(*speakers).unwrap()), turns, "{speakers:?}");
        }
        println!("{} counts from the kept voices in {:.1?}", seen.len(), t.elapsed());
        let _ = std::fs::remove_dir_all(&store);
    }

    /// Time the voice comparisons alone for several `workers x threads` layouts, on the first
    /// `AVSKRIFT_DIARIZE_BENCH_PAIRS` (default 1500) of a real recording, and check that they all give
    /// the same voice prints as one extractor on 4 threads (the old way).
    /// `AVSKRIFT_DIARIZE_BENCH="8x1,4x2,16x1"`.
    #[test]
    #[ignore]
    fn embedding_layouts() {
        let wav = std::path::PathBuf::from(std::env::var("AVSKRIFT_DIARIZE_TEST_AUDIO").unwrap());
        let audio = crate::audio::load(&wav).unwrap();
        let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/diarization");
        let (seg, emb) = (resources.join("segmentation.onnx"), resources.join("embedding.onnx"));
        let mut segmenter = Segmenter::load(&seg).unwrap();
        let labels = segmenter.run(&audio.samples, &mut |_, _| {}).unwrap();
        let mut todo = chunk_speaker_ranges(&segmenter.meta, &labels);
        let n: usize = std::env::var("AVSKRIFT_DIARIZE_BENCH_PAIRS").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
        todo.truncate(n);
        let layouts = std::env::var("AVSKRIFT_DIARIZE_BENCH").unwrap_or_else(|_| "1x4,8x1".into());
        let rate = segmenter.meta.sample_rate;
        let t = std::time::Instant::now();
        let reference = embed_with(&emb, &audio.samples, &todo, rate, 1, 4, &mut |_| {}).unwrap();
        println!("1x4 (old): {} pairs in {:.1?}", todo.len(), t.elapsed());
        for layout in layouts.split(',') {
            let (w, th) = layout.split_once('x').unwrap();
            let (w, th): (usize, usize) = (w.trim().parse().unwrap(), th.trim().parse().unwrap());
            let t = std::time::Instant::now();
            let got = embed_with(&emb, &audio.samples, &todo, rate, w, th, &mut |_| {}).unwrap();
            let worst = got
                .iter()
                .zip(&reference)
                .flat_map(|(a, b)| a.iter().flatten().zip(b.iter().flatten()).map(|(x, y)| (x - y).abs()))
                .fold(0f32, f32::max);
            println!("{w}x{th}: {:.1?}, largest difference from the old way {worst:e}", t.elapsed());
        }
    }
}
