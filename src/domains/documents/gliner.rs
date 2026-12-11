//! Zero-shot entity spans from GLiNER2.5 multi (`tools::models`), run on
//! device through ONNX Runtime. Ported from the `attributes` repository's
//! `pocs/gliner2`, which follows fastino-ai/GLiNER2's `processor.py`. Only
//! finds the spans of a text matching labels given in plain words ("net
//! pay", "invoice number"), each optionally described: which labels to look
//! for, and what to make of the spans, is up to the caller.
//!
//! The encoder reads `( [P] entities [DESCRIPTION] label: description… (
//! [E] label … ) ) [SEP_TEXT] word word …`, every piece tokenized on its
//! own and the words lowercased. The span head then scores spans of the
//! words (each word being its first token's hidden state) against each
//! label (its `[E]` token's).

use std::borrow::Cow;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use regex::Regex;
use tokenizers::Tokenizer;

use crate::tools::models::{
    GLINER2_5_MULTI_BOUNDARY, GLINER2_5_MULTI_ENCODER, GLINER2_5_MULTI_TOKENIZER, ModelStore,
};
use crate::tools::onnx;
use crate::{ErrorContext as _, ErrorKind, Result};

/// Words per model call: GLiNER2's `split_text_into_chunks` defaults.
/// Windows overlap by [`OVERLAP`] words, so a span on a boundary is still
/// seen whole by one of them.
const WINDOW: usize = 384;
const OVERLAP: usize = 64;
/// At most this many threads run the model, so it never takes over a
/// device's every core.
const MAX_THREADS: usize = 4;
/// GLiNER2's special tokens, by their name in its tokenizer.
const PROMPT_TOKEN: &str = "[P]";
const ENTITY_TOKEN: &str = "[E]";
const SEP_TEXT_TOKEN: &str = "[SEP_TEXT]";
/// The task the labels are entity types of, in the prompt.
const TASK: &str = "entities";
/// The span head's inputs and outputs.
const TOKEN_STATES: &str = "token_states";
const TEXT_MASK: &str = "text_mask";
const QUERY_STATES: &str = "query_states";
const QUERY_MASK: &str = "query_mask";
const PAIR_LOGITS: &str = "pair_logits";
const CANDIDATE_INDICES: &str = "candidate_indices";
const CANDIDATE_VALID: &str = "candidate_valid";

/// What to look for: an entity type in plain words.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Label {
    /// The entity type ("net pay"): a short one works better than a
    /// sentence.
    pub(crate) name: String,
    /// What it means, when its name alone is ambiguous ("the seller, not
    /// the customer").
    pub(crate) description: Option<String>,
}

/// A span of text matching one of the labels looked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Span {
    /// The label's index among those looked for.
    pub(crate) label: usize,
    /// Its byte range in the text.
    pub(crate) bytes: Range<usize>,
    /// How sure the model is, from 0 to 1.
    pub(crate) score: f32,
}

/// Finds the spans of a text matching labels given in plain words.
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait SpanFinder: Send + Sync {
    /// Fetches the model (see [`ModelStore::ensure`]) and loads it, unless
    /// that's already done: a failure is retried on the next call.
    async fn load(&self) -> Result<()>;

    /// Keeps the model in memory, once loaded, until the returned hold is
    /// dropped: it's otherwise unloaded once unused for a while (see
    /// [`OnnxGliner::new`]). Doesn't load it.
    fn hold(&self) -> ModelHold;

    /// Every span of `text` matching one of `labels` with a score of at
    /// least `threshold`, best first. Overlapping spans are all kept, and a
    /// span on the boundary between two windows of the text can come twice.
    /// Only the first `max_words` words of `text` are read. Fetches and
    /// loads the model first if needed (a failure is retried on the next
    /// call), unless there is nothing to look for.
    async fn spans(
        &self,
        text: String,
        labels: Vec<Label>,
        threshold: f32,
        max_words: usize,
    ) -> Result<Vec<Span>>;
}

/// Keeps a [`SpanFinder`]'s model in memory until dropped (see
/// [`SpanFinder::hold`]).
#[must_use = "the model may be unloaded as soon as its hold is dropped"]
pub(crate) struct ModelHold(Option<Box<dyn FnOnce() + Send>>);

impl ModelHold {
    /// A hold running `release` when dropped.
    pub(crate) fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
}

impl Drop for ModelHold {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

impl std::fmt::Debug for ModelHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModelHold")
    }
}

/// The [`SpanFinder`] running GLiNER2.5 multi. Its sessions are loaded on
/// the first call that needs them, and unloaded once nothing has used nor
/// held them for its idle timeout: a call holds them while it runs.
pub(crate) struct OnnxGliner {
    models: Arc<ModelStore>,
    threads: usize,
    idle_timeout: Duration,
    slot: Arc<Mutex<Slot<Loaded>>>,
    /// Taken while loading, so concurrent calls load the model once.
    loading: tokio::sync::Mutex<()>,
}

/// What [`OnnxGliner`] keeps between calls: its loaded model `T`.
struct Slot<T> {
    loaded: Option<Arc<T>>,
    /// How many [`ModelHold`]s are alive.
    holds: usize,
    /// Bumped whenever the last hold is released, so an unload scheduled
    /// before then knows the model has been used since.
    released: u64,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            loaded: None,
            holds: 0,
            released: 0,
        }
    }
}

impl OnnxGliner {
    /// A finder fetching its model from `models`, and unloading it once
    /// nothing has used nor held it for `idle_timeout`.
    pub(crate) fn new(models: Arc<ModelStore>, idle_timeout: Duration) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());

        Self {
            models,
            threads: (cores / 2).clamp(1, MAX_THREADS),
            idle_timeout,
            slot: Arc::new(Mutex::new(Slot::default())),
            loading: tokio::sync::Mutex::new(()),
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot<Loaded>> {
        lock(&self.slot)
    }

    async fn loaded(&self) -> Result<Arc<Loaded>> {
        if let Some(loaded) = self.slot().loaded.clone() {
            return Ok(loaded);
        }
        let _loading = self.loading.lock().await;
        if let Some(loaded) = self.slot().loaded.clone() {
            return Ok(loaded);
        }

        let files = ModelFiles {
            encoder: self
                .models
                .ensure(&GLINER2_5_MULTI_ENCODER)
                .await
                .context("failed to fetch the GLiNER encoder")?,
            boundary: self
                .models
                .ensure(&GLINER2_5_MULTI_BOUNDARY)
                .await
                .context("failed to fetch the GLiNER span head")?,
            tokenizer: self
                .models
                .ensure(&GLINER2_5_MULTI_TOKENIZER)
                .await
                .context("failed to fetch the GLiNER model's tokenizer")?,
        };
        let loaded = self
            .open(files)
            .await
            .context("failed to open the GLiNER model")?;
        self.slot().loaded = Some(loaded.clone());
        tracing::debug!("the GLiNER model is loaded");
        Ok(loaded)
    }

    async fn open(&self, files: ModelFiles) -> Result<Arc<Loaded>> {
        let threads = self.threads;

        tokio::task::spawn_blocking(move || Loaded::open(&files, threads))
            .await
            .context("the GLiNER model loading task failed")?
            .map(Arc::new)
    }
}

fn lock<T>(slot: &Mutex<Slot<T>>) -> std::sync::MutexGuard<'_, Slot<T>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds `slot`'s model (see [`SpanFinder::hold`]), released (see
/// [`release`]) when the returned hold is dropped.
fn hold<T: Send + Sync + 'static>(slot: &Arc<Mutex<Slot<T>>>, idle_timeout: Duration) -> ModelHold {
    lock(slot).holds += 1;
    let slot = slot.clone();
    ModelHold::new(move || release(&slot, idle_timeout))
}

/// Releases a hold on `slot`'s model: the last one released schedules it to
/// be unloaded `idle_timeout` later, unless it's held again before then.
/// Without a Tokio runtime to wait on, the model just stays loaded.
fn release<T: Send + Sync + 'static>(slot: &Arc<Mutex<Slot<T>>>, idle_timeout: Duration) {
    let released = {
        let mut slot = lock(slot);
        slot.holds -= 1;
        if slot.holds > 0 {
            return;
        }
        slot.released += 1;
        if slot.loaded.is_none() {
            return;
        }
        slot.released
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };

    // From now, not from whenever the task first runs.
    let deadline = tokio::time::Instant::now() + idle_timeout;
    let slot = Arc::downgrade(slot);
    runtime.spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let Some(slot) = slot.upgrade() else {
            return;
        };
        let mut slot = lock(&slot);
        if slot.holds == 0 && slot.released == released && slot.loaded.take().is_some() {
            tracing::debug!("unloaded the GLiNER model, unused for {idle_timeout:?}");
        }
    });
}

#[async_trait]
impl SpanFinder for OnnxGliner {
    async fn load(&self) -> Result<()> {
        let _hold = self.hold();
        self.loaded().await.map(|_| ())
    }

    fn hold(&self) -> ModelHold {
        hold(&self.slot, self.idle_timeout)
    }

    async fn spans(
        &self,
        text: String,
        labels: Vec<Label>,
        threshold: f32,
        max_words: usize,
    ) -> Result<Vec<Span>> {
        // `split_words` only skips whitespace: a blank text has no word.
        if labels.is_empty() || max_words == 0 || text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let _hold = self.hold();
        let loaded = self
            .loaded()
            .await
            .context("failed to load the GLiNER model to find spans")?;

        tokio::task::spawn_blocking(move || loaded.spans(&text, &labels, threshold, max_words))
            .await
            .context("the GLiNER task failed")?
            .context("failed to find spans with GLiNER")
    }
}

/// The model's files, fetched.
struct ModelFiles {
    encoder: PathBuf,
    boundary: PathBuf,
    tokenizer: PathBuf,
}

/// GLiNER2's special token ids, from its tokenizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Special {
    /// `[P]`, before the task.
    prompt: u32,
    /// `[E]`, before each label.
    entity: u32,
    /// `[SEP_TEXT]`, between the prompt and the words.
    sep_text: u32,
}

struct Loaded {
    /// `Session::run` takes `&mut self`.
    encoder: Mutex<Session>,
    boundary: Mutex<Session>,
    tokenizer: Tokenizer,
    special: Special,
    /// The inputs the encoder declares, and its (first) output's name.
    encoder_inputs: Vec<String>,
    encoder_output: String,
}

impl Loaded {
    fn open(files: &ModelFiles, threads: usize) -> Result<Self> {
        let encoder =
            onnx::session(&files.encoder, threads).context("failed to load the GLiNER encoder")?;
        let boundary = onnx::session(&files.boundary, threads)
            .context("failed to load the GLiNER span head")?;
        let tokenizer = onnx::tokenizer(&files.tokenizer)
            .context("failed to load the GLiNER model's tokenizer")?;
        let token = |name: &str| -> Result<u32> {
            tokenizer.token_to_id(name).ok_or_else(|| {
                ErrorKind::InvalidModel(format!("the GLiNER tokenizer has no {name} token")).into()
            })
        };
        let special = Special {
            prompt: token(PROMPT_TOKEN)?,
            entity: token(ENTITY_TOKEN)?,
            sep_text: token(SEP_TEXT_TOKEN)?,
        };
        let encoder_inputs = encoder
            .inputs()
            .iter()
            .map(|input| input.name().to_string())
            .collect();
        let encoder_output = encoder
            .outputs()
            .first()
            .map(|output| output.name().to_string())
            .ok_or_else(|| {
                ErrorKind::InvalidModel("the GLiNER encoder has no output".to_string())
            })?;

        Ok(Self {
            encoder: Mutex::new(encoder),
            boundary: Mutex::new(boundary),
            tokenizer,
            special,
            encoder_inputs,
            encoder_output,
        })
    }

    /// `piece`'s token ids, without special tokens around them.
    fn tokenize(&self, piece: &str) -> Result<Vec<u32>> {
        let encoding = self
            .tokenizer
            .encode(piece, false)
            .map_err(ErrorKind::Tokenizer)
            .context("the GLiNER tokenizer failed")?;
        Ok(encoding.get_ids().to_vec())
    }

    fn spans(
        &self,
        text: &str,
        labels: &[Label],
        threshold: f32,
        max_words: usize,
    ) -> Result<Vec<Span>> {
        let prompt = prompt(labels, self.special, |piece| self.tokenize(piece))
            .context("failed to build the GLiNER prompt")?;

        find_spans(text, labels.len(), threshold, max_words, |words| {
            self.run(&prompt, words)
        })
    }

    /// Runs the encoder then the span head on one window's (lowercased)
    /// `words`.
    fn run(&self, prompt: &Prompt, words: &[&str]) -> Result<Candidates> {
        let mut pieces = Vec::with_capacity(words.len());
        for word in words {
            pieces.push(self.tokenize(word).context("failed to tokenize the text")?);
        }
        let (input_ids, firsts) = encoder_ids(&prompt.ids, &pieces);
        let n_tokens = input_ids.len();
        let int = |name: &'static str, values: Vec<i64>| {
            Tensor::from_array((vec![1, n_tokens], values))
                .map(SessionInputValue::from)
                .with_context(|| format!("failed to build the GLiNER encoder's {name} input"))
                .map(|value| (name, value))
        };
        let built = vec![
            int("input_ids", input_ids)?,
            int("attention_mask", vec![1; n_tokens])?,
            int("token_type_ids", vec![0; n_tokens])?,
        ];
        let inputs = select_inputs(&self.encoder_inputs, built)
            .context("failed to match the GLiNER encoder's inputs")?;

        let mut encoder = self.encoder.lock().unwrap_or_else(PoisonError::into_inner);
        let mut boundary = self.boundary.lock().unwrap_or_else(PoisonError::into_inner);
        let (encoder, boundary): (&mut Session, &mut Session) = (&mut *encoder, &mut *boundary);
        let output = self.encoder_output.as_str();
        let queries = &prompt.queries;
        onnx::exclusively(move || {
            let (token_states, query_states, width) = {
                let outputs = encoder
                    .run(inputs)
                    .context("failed to run the GLiNER encoder")?;
                let hidden = outputs.get(output).ok_or_else(|| {
                    ErrorKind::InvalidModel(format!("the GLiNER encoder has no {output} output"))
                })?;
                let (shape, hidden) = hidden
                    .try_extract_tensor::<f32>()
                    .context("failed to read the GLiNER encoder's hidden states")?;
                let width = hidden_width(shape, n_tokens, hidden.len())?;
                (
                    gather(hidden, width, &firsts),
                    gather(hidden, width, queries),
                    width,
                )
            };
            run_boundary(boundary, token_states, query_states, width, words.len())
        })
    }
}

/// Runs the span head on a window's `n_words` word and labels' hidden
/// states, each `width` wide.
fn run_boundary(
    boundary: &mut Session,
    token_states: Vec<f32>,
    query_states: Vec<f32>,
    width: usize,
    n_words: usize,
) -> Result<Candidates> {
    let n_labels = query_states.len() / width;
    let input = |name: &'static str, value: ort::Result<SessionInputValue<'static>>| {
        value
            .with_context(|| format!("failed to build the GLiNER span head's {name} input"))
            .map(|value| (name, value))
    };
    let inputs = vec![
        input(
            TOKEN_STATES,
            Tensor::from_array(([1, n_words, width], token_states)).map(Into::into),
        )?,
        input(
            TEXT_MASK,
            Tensor::from_array(([1, n_words], vec![true; n_words])).map(Into::into),
        )?,
        input(
            QUERY_STATES,
            Tensor::from_array(([1, n_labels, width], query_states)).map(Into::into),
        )?,
        input(
            QUERY_MASK,
            Tensor::from_array(([1, n_labels], vec![true; n_labels])).map(Into::into),
        )?,
    ];
    let outputs = boundary
        .run(inputs)
        .context("failed to run the GLiNER span head")?;
    let output = |name: &str| {
        outputs.get(name).ok_or_else(|| {
            crate::Error::from(ErrorKind::InvalidModel(format!(
                "the GLiNER span head has no {name} output"
            )))
        })
    };

    let (shape, logits) = output(PAIR_LOGITS)?
        .try_extract_tensor::<f32>()
        .context("failed to read the GLiNER span head's logits")?;
    let indices = output(CANDIDATE_INDICES)?;
    let indices = match indices.try_extract_tensor::<i64>() {
        Ok((_, indices)) => indices.to_vec(),
        Err(_) => indices
            .try_extract_tensor::<i32>()
            .context("failed to read the GLiNER span head's candidates")?
            .1
            .iter()
            .map(|&index| i64::from(index))
            .collect(),
    };
    let (_, valid) = output(CANDIDATE_VALID)?
        .try_extract_tensor::<bool>()
        .context("failed to read which of the GLiNER span head's candidates are valid")?;

    Ok(Candidates {
        shape: shape.to_vec(),
        logits: logits.to_vec(),
        indices,
        valid: valid.to_vec(),
    })
}

/// The width of the encoder's `[1, n_tokens, width]` hidden states, given
/// their `shape` and number of `values`.
fn hidden_width(shape: &[i64], n_tokens: usize, values: usize) -> Result<usize> {
    match *shape {
        [1, tokens, width]
            if usize::try_from(tokens).ok() == Some(n_tokens)
                && width > 0
                && usize::try_from(width).ok().map(|width| width * n_tokens) == Some(values) =>
        {
            Ok(width as usize)
        }
        _ => Err(ErrorKind::InvalidModel(format!(
            "the GLiNER encoder returned hidden states of shape {shape:?} for {n_tokens} tokens"
        ))
        .into()),
    }
}

/// GLiNER2's word splitter (its `WhitespaceTokenSplitter`), as byte
/// ranges: a URL, an email address or a `@handle` whole, else runs of
/// letters, digits and underscores joined across single hyphens or
/// underscores between two of them; any other non-whitespace character is a
/// word of its own.
fn split_words(text: &str) -> Vec<Range<usize>> {
    #[allow(
        clippy::expect_used,
        reason = "a constant pattern, checked by the tests"
    )]
    static WORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:https?://\S+|www\.\S+)|[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}|@[a-z0-9_]+|\w+(?:[-_]\w+)*|\S",
        )
        .expect("the word regex is valid")
    });
    WORD.find_iter(text).map(|word| word.range()).collect()
}

/// The ranges of word indices each model call reads, out of `n_words`: at
/// most [`WINDOW`] words each, each starting [`OVERLAP`] words before the
/// previous one ends.
fn windows(n_words: usize) -> Vec<Range<usize>> {
    let mut windows = Vec::new();
    let mut start = 0;
    while start < n_words {
        let end = (start + WINDOW).min(n_words);
        windows.push(start..end);
        if end == n_words {
            break;
        }
        start = end - OVERLAP;
    }
    windows
}

/// The tokens preceding every window's words.
#[derive(Debug, PartialEq)]
struct Prompt {
    /// `( [P] entities… ( [E] label … ) ) [SEP_TEXT]`.
    ids: Vec<u32>,
    /// Where each label's `[E]` is in `ids`, in the labels' order.
    queries: Vec<usize>,
}

/// GLiNER2's prompt for `labels`, each piece tokenized on its own by
/// `tokenize`. Descriptions follow the task in its own piece
/// (`entities [DESCRIPTION] label: description…`), as GLiNER2's
/// `_transform_schema` puts them.
fn prompt(
    labels: &[Label],
    special: Special,
    mut tokenize: impl FnMut(&str) -> Result<Vec<u32>>,
) -> Result<Prompt> {
    let mut piece = |piece: &str| {
        tokenize(piece).with_context(|| format!("failed to tokenize the prompt's {piece:?}"))
    };
    let mut task = TASK.to_string();
    for label in labels {
        if let Some(description) = &label.description {
            task.push_str(&format!(" [DESCRIPTION] {}: {description}", label.name));
        }
    }

    let mut ids = piece("(")?;
    ids.push(special.prompt);
    ids.extend(piece(&task)?);
    ids.extend(piece("(")?);
    let mut queries = Vec::with_capacity(labels.len());
    for label in labels {
        queries.push(ids.len());
        ids.push(special.entity);
        ids.extend(piece(&label.name)?);
    }
    ids.extend(piece(")")?);
    ids.extend(piece(")")?);
    ids.push(special.sep_text);
    Ok(Prompt { ids, queries })
}

/// The encoder's input ids for one window, the `prompt` then each word's
/// `pieces`, and where each word's first token is among them. A word with no
/// token points at the next word's first (or past the end).
fn encoder_ids(prompt: &[u32], pieces: &[Vec<u32>]) -> (Vec<i64>, Vec<usize>) {
    let mut ids: Vec<i64> = prompt.iter().map(|&id| i64::from(id)).collect();
    let mut firsts = Vec::with_capacity(pieces.len());
    for word in pieces {
        firsts.push(ids.len());
        ids.extend(word.iter().map(|&id| i64::from(id)));
    }
    (ids, firsts)
}

/// The rows at `positions` of `hidden`, `width` values each, concatenated.
/// A position past the last row is the last row, as GLiNER2's placeholder
/// for a word with no token.
fn gather(hidden: &[f32], width: usize, positions: &[usize]) -> Vec<f32> {
    let last = (hidden.len() / width).saturating_sub(1);
    positions
        .iter()
        .flat_map(|&position| {
            let row = position.min(last);
            &hidden[row * width..(row + 1) * width]
        })
        .copied()
        .collect()
}

/// Keeps the `built` inputs the model declares, failing if it declares one
/// that isn't built.
fn select_inputs<T>(
    declared: &[String],
    mut built: Vec<(&'static str, T)>,
) -> Result<Vec<(&'static str, T)>> {
    if let Some(unknown) = declared
        .iter()
        .find(|name| !built.iter().any(|(built, _)| built == name))
    {
        return Err(ErrorKind::InvalidModel(format!(
            "the GLiNER model expects an unknown input {unknown}"
        ))
        .into());
    }
    built.retain(|(name, _)| declared.iter().any(|declared| declared == name));
    Ok(built)
}

/// The span head's output for one window.
#[derive(Debug, Clone, PartialEq)]
struct Candidates {
    /// `pair_logits`' shape: `[1, labels, candidates]`.
    shape: Vec<i64>,
    /// Each candidate span's logit, for each label.
    logits: Vec<f32>,
    /// Each candidate's `[first word, end word)`, for each label.
    indices: Vec<i64>,
    /// Whether each candidate is a span of the window, for each label.
    valid: Vec<bool>,
}

/// Splits `text` into words (after GLiNER2's `_normalize_text`, which ends
/// a text without a sentence's final punctuation with a period), keeps the
/// first `max_words`, and reads them, lowercased, in [`windows`] through
/// `run`, returning the spans of `text` scoring at least `threshold`, best
/// first.
fn find_spans(
    text: &str,
    n_labels: usize,
    threshold: f32,
    max_words: usize,
    mut run: impl FnMut(&[&str]) -> Result<Candidates>,
) -> Result<Vec<Span>> {
    if n_labels == 0 || text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let normalized: Cow<'_, str> = if text.ends_with(['.', '!', '?']) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("{text}."))
    };
    let mut words = split_words(&normalized);
    words.truncate(max_words);
    let lowercased: Vec<String> = words
        .iter()
        .map(|word| normalized[word.clone()].to_lowercase())
        .collect();

    let mut spans = Vec::new();
    for window in windows(words.len()) {
        let texts: Vec<&str> = lowercased[window.clone()]
            .iter()
            .map(String::as_str)
            .collect();
        let found = run(&texts)
            .and_then(|candidates| decode(&candidates, &words[window.clone()], n_labels, threshold))
            .with_context(|| format!("failed to read words {}..{}", window.start, window.end))?;
        // The period `_normalize_text` added isn't in the text.
        spans.extend(
            found
                .into_iter()
                .filter(|span| span.bytes.end <= text.len()),
        );
    }
    spans.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(spans)
}

/// Reads one window's [`Candidates`]: each the score of a span of `words`
/// (the window's words' byte ranges) for one label. Keeps the valid spans
/// scoring at least `threshold` within the window, as byte ranges.
fn decode(
    candidates: &Candidates,
    words: &[Range<usize>],
    n_labels: usize,
    threshold: f32,
) -> Result<Vec<Span>> {
    let per_label = match *candidates.shape {
        [1, labels, per_label] if usize::try_from(labels).ok() == Some(n_labels) => {
            usize::try_from(per_label).ok()
        }
        _ => None,
    };
    let Some(per_label) = per_label.filter(|&per_label| {
        let count = n_labels * per_label;
        candidates.logits.len() == count
            && candidates.valid.len() == count
            && candidates.indices.len() == count * 2
    }) else {
        return Err(ErrorKind::InvalidModel(format!(
            "the GLiNER span head returned {} logits of shape {:?}, {} candidates and {} validities for {n_labels} labels",
            candidates.logits.len(),
            candidates.shape,
            candidates.indices.len(),
            candidates.valid.len(),
        ))
        .into());
    };

    let mut spans = Vec::new();
    for (k, logit) in candidates.logits.iter().enumerate() {
        let score = 1.0 / (1.0 + (-logit).exp());
        if !candidates.valid[k] || score < threshold {
            continue;
        }
        let (Ok(start), Ok(end)) = (
            usize::try_from(candidates.indices[k * 2]),
            usize::try_from(candidates.indices[k * 2 + 1]),
        ) else {
            continue;
        };
        if start < end && end <= words.len() {
            spans.push(Span {
                label: k / per_label,
                bytes: words[start].start..words[end - 1].end,
                score,
            });
        }
    }
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    fn words(text: &str) -> Vec<&str> {
        split_words(text)
            .into_iter()
            .map(|word| &text[word])
            .collect()
    }

    #[test]
    fn split_words_splits_like_gliner2() {
        assert_eq!(
            words("Net à payer : 1 234,56 € (jean-pierre_x) -"),
            [
                "Net",
                "à",
                "payer",
                ":",
                "1",
                "234",
                ",",
                "56",
                "€",
                "(",
                "jean-pierre_x",
                ")",
                "-"
            ]
        );
    }

    #[test]
    fn split_words_keeps_urls_emails_and_handles_whole() {
        assert_eq!(
            words(
                "See https://example.org/a?b=1, www.example.org or write to a.b-c@example.fr @fyde_lab."
            ),
            [
                "See",
                "https://example.org/a?b=1,",
                "www.example.org",
                "or",
                "write",
                "to",
                "a.b-c@example.fr",
                "@fyde_lab",
                "."
            ]
        );
    }

    #[test]
    fn split_words_returns_byte_ranges_in_multibyte_text() {
        let text = "Échéance\u{a0}: 15 février — 日本語テキスト";

        assert_eq!(
            split_words(text),
            [0..10, 12..13, 14..16, 17..25, 26..29, 30..51]
        );
        assert_eq!(
            words(text),
            ["Échéance", ":", "15", "février", "—", "日本語テキスト"]
        );
    }

    #[test]
    fn split_words_joins_words_across_hyphens_and_underscores() {
        assert_eq!(
            words("Saint-Étienne-du-Rouvray n_facture __init__ a--b -a a- _"),
            [
                "Saint-Étienne-du-Rouvray",
                "n_facture",
                "__init__",
                "a",
                "-",
                "-",
                "b",
                "-",
                "a",
                "a",
                "-",
                "_"
            ]
        );
    }

    #[test]
    fn split_words_makes_every_punctuation_mark_a_word() {
        assert_eq!(
            words("TVA(20%):«ok»!?..."),
            [
                "TVA", "(", "20", "%", ")", ":", "«", "ok", "»", "!", "?", ".", ".", "."
            ]
        );
    }

    #[test]
    fn split_words_skips_every_kind_of_whitespace() {
        assert_eq!(words(" \t\n\r\u{a0}\u{2003}a\n\nb "), ["a", "b"]);
        assert!(split_words(" \n\t").is_empty());
        assert!(split_words("").is_empty());
    }

    #[test]
    fn windows_overlap_by_64_words() {
        assert_eq!(windows(1000), [0..384, 320..704, 640..1000]);
    }

    #[test]
    fn windows_fit_a_short_text_in_one() {
        assert_eq!(windows(1), [Range { start: 0, end: 1 }]);
        assert_eq!(
            windows(WINDOW),
            [Range {
                start: 0,
                end: WINDOW
            }]
        );
        assert_eq!(windows(WINDOW + 1), [0..384, 320..385]);
    }

    #[test]
    fn windows_of_no_word_are_none() {
        assert!(windows(0).is_empty());
    }

    const SPECIAL: Special = Special {
        prompt: 900,
        entity: 901,
        sep_text: 902,
    };

    /// A tokenizer turning each piece into one token per character, its
    /// code point, recording the pieces it's given.
    fn char_tokenizer(pieces: &mut Vec<String>) -> impl FnMut(&str) -> Result<Vec<u32>> + '_ {
        move |piece| {
            pieces.push(piece.to_string());
            Ok(piece.chars().map(u32::from).collect())
        }
    }

    fn label(name: &str, description: Option<&str>) -> Label {
        Label {
            name: name.to_string(),
            description: description.map(str::to_string),
        }
    }

    #[test]
    fn prompt_lists_each_label_after_an_entity_token() {
        let mut pieces = Vec::new();

        let prompt = prompt(
            &[label("ab", None), label("c", None)],
            SPECIAL,
            char_tokenizer(&mut pieces),
        )
        .unwrap();

        let (open, close) = (u32::from('('), u32::from(')'));
        let task: Vec<u32> = TASK.chars().map(u32::from).collect();
        let mut expected = vec![open, SPECIAL.prompt];
        expected.extend(&task);
        expected.extend([open, SPECIAL.entity, u32::from('a'), u32::from('b')]);
        expected.extend([
            SPECIAL.entity,
            u32::from('c'),
            close,
            close,
            SPECIAL.sep_text,
        ]);
        assert_eq!(prompt.ids, expected);
        let entity = 2 + task.len() + 1;
        assert_eq!(prompt.queries, [entity, entity + 3]);
        assert!(
            prompt
                .queries
                .iter()
                .all(|&q| prompt.ids[q] == SPECIAL.entity)
        );
        assert_eq!(pieces, ["(", "entities", "(", "ab", "c", ")", ")"]);
    }

    #[test]
    fn prompt_describes_labels_after_the_task_in_its_piece() {
        let mut pieces = Vec::new();

        prompt(
            &[
                label("supplier", Some("the seller, not the customer")),
                label("invoice date", None),
                label("total", Some("tax included")),
            ],
            SPECIAL,
            char_tokenizer(&mut pieces),
        )
        .unwrap();

        assert_eq!(
            pieces[1],
            "entities [DESCRIPTION] supplier: the seller, not the customer \
             [DESCRIPTION] total: tax included"
        );
        assert_eq!(pieces[3..6], ["supplier", "invoice date", "total"]);
    }

    #[test]
    fn prompt_fails_with_context_when_tokenizing_fails() {
        let err = prompt(&[label("total", None)], SPECIAL, |piece| {
            if piece == "total" {
                Err(ErrorKind::InvalidModel("no".to_string()).into())
            } else {
                Ok(Vec::new())
            }
        })
        .unwrap_err();

        assert!(err.has_context());
        assert!(err.to_string().contains("\"total\""), "{err}");
    }

    #[test]
    fn encoder_ids_point_at_each_words_first_token() {
        let (ids, firsts) = encoder_ids(&[7, 8], &[vec![10], vec![11, 12, 13], vec![], vec![14]]);

        assert_eq!(ids, [7, 8, 10, 11, 12, 13, 14]);
        // The third word has no token: it points at the fourth's.
        assert_eq!(firsts, [2, 3, 6, 6]);
    }

    #[test]
    fn gather_takes_rows_clamping_past_the_last() {
        let hidden = [0.0, 0.1, 1.0, 1.1, 2.0, 2.1];

        assert_eq!(
            gather(&hidden, 2, &[2, 0, 5]),
            [2.0, 2.1, 0.0, 0.1, 2.0, 2.1]
        );
        assert!(gather(&hidden, 2, &[]).is_empty());
    }

    #[test]
    fn hidden_width_checks_the_encoders_shape() {
        assert_eq!(hidden_width(&[1, 3, 4], 3, 12).unwrap(), 4);

        for (shape, values) in [
            (vec![1, 3, 4], 11),
            (vec![1, 2, 4], 12),
            (vec![2, 3, 4], 12),
            (vec![1, 12], 12),
            (vec![1, 3, 0], 0),
        ] {
            let err = hidden_width(&shape, 3, values).unwrap_err();

            assert_eq!(err.code(), ErrorCode::ModelLoadFailed, "{shape:?}");
        }
    }

    fn declared(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn select_inputs_passes_only_the_declared_inputs() {
        let built = vec![
            ("input_ids", 1),
            ("attention_mask", 2),
            ("token_type_ids", 3),
        ];

        let selected = select_inputs(&declared(&["attention_mask", "input_ids"]), built).unwrap();

        assert_eq!(selected, [("input_ids", 1), ("attention_mask", 2)]);
    }

    #[test]
    fn select_inputs_fails_on_an_input_it_doesnt_build() {
        let built = vec![("input_ids", 1)];

        let err = select_inputs(&declared(&["input_ids", "position_ids"]), built).unwrap_err();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.to_string().contains("position_ids"), "{err}");
    }

    /// The logit whose sigmoid is `score`.
    fn logit(score: f32) -> f32 {
        (score / (1.0 - score)).ln()
    }

    /// Candidates for `n_labels` labels, each `[start, end)` of `spans`
    /// for every label, all scoring 0.01 but `scores`' `((label, span),
    /// score)`. `invalid` candidates (`(label, span)`) aren't valid.
    fn candidates(
        n_labels: usize,
        spans: &[(i64, i64)],
        scores: &[((usize, usize), f32)],
        invalid: &[(usize, usize)],
    ) -> Candidates {
        let count = n_labels * spans.len();
        let mut logits = vec![logit(0.01); count];
        for &((label, span), score) in scores {
            logits[label * spans.len() + span] = logit(score);
        }
        let mut valid = vec![true; count];
        for &(label, span) in invalid {
            valid[label * spans.len() + span] = false;
        }
        Candidates {
            shape: vec![1, n_labels as i64, spans.len() as i64],
            logits,
            indices: (0..n_labels)
                .flat_map(|_| spans.iter().flat_map(|&(start, end)| [start, end]))
                .collect(),
            valid,
        }
    }

    fn assert_spans(actual: &[Span], expected: &[(usize, Range<usize>, f32)]) {
        assert_eq!(actual.len(), expected.len(), "{actual:?}");
        for (span, (label, bytes, score)) in actual.iter().zip(expected) {
            assert_eq!((span.label, &span.bytes), (*label, bytes), "{actual:?}");
            assert!((span.score - score).abs() < 1e-4, "{actual:?}");
        }
    }

    #[test]
    fn decode_reads_each_candidate_of_each_label_as_a_word_range() {
        let words = [0..3, 4..7, 8..11, 12..15];
        let found = candidates(
            2,
            &[(0, 1), (1, 4), (2, 3)],
            &[((0, 1), 0.9), ((1, 0), 0.8), ((1, 2), 0.7)],
            &[],
        );

        let spans = decode(&found, &words, 2, 0.5).unwrap();

        assert_spans(&spans, &[(0, 4..15, 0.9), (1, 0..3, 0.8), (1, 8..11, 0.7)]);
    }

    #[test]
    fn decode_keeps_valid_scores_at_or_above_the_threshold() {
        let words = [0..1, 2..3];
        let found = candidates(
            1,
            &[(0, 1), (0, 2), (1, 2)],
            &[((0, 0), 0.6), ((0, 1), 0.5), ((0, 2), 0.4)],
            &[],
        );
        assert_spans(
            &decode(&found, &words, 1, 0.5).unwrap(),
            &[(0, 0..1, 0.6), (0, 0..3, 0.5)],
        );

        let found = candidates(
            1,
            &[(0, 1), (0, 2)],
            &[((0, 0), 0.9), ((0, 1), 0.9)],
            &[(0, 0)],
        );
        assert_spans(&decode(&found, &words, 1, 0.5).unwrap(), &[(0, 0..3, 0.9)]);
    }

    #[test]
    fn decode_drops_candidates_outside_the_window_or_empty() {
        let words = [0..1, 2..3];
        let found = candidates(
            1,
            &[(1, 3), (-1, 1), (1, 1), (2, 1), (1, 2)],
            &[
                ((0, 0), 0.99),
                ((0, 1), 0.99),
                ((0, 2), 0.99),
                ((0, 3), 0.99),
                ((0, 4), 0.9),
            ],
            &[],
        );

        let spans = decode(&found, &words, 1, 0.5).unwrap();

        assert_spans(&spans, &[(0, 2..3, 0.9)]);
    }

    #[test]
    fn decode_rejects_candidates_that_dont_match_the_labels() {
        let words = [0..1, 2..3];
        let good = candidates(2, &[(0, 1), (1, 2)], &[], &[]);
        let mut bad = Vec::new();
        for shape in [vec![1, 3, 2], vec![2, 2, 2], vec![1, 4], vec![1, 2, 3]] {
            bad.push(Candidates {
                shape,
                ..good.clone()
            });
        }
        let mut short = good.clone();
        short.logits.pop();
        bad.push(short);
        let mut short = good.clone();
        short.indices.pop();
        bad.push(short);
        let mut short = good.clone();
        short.valid.pop();
        bad.push(short);

        for candidates in bad {
            let err = decode(&candidates, &words, 2, 0.5).unwrap_err();

            assert_eq!(err.code(), ErrorCode::ModelLoadFailed, "{candidates:?}");
        }
    }

    /// `n` words `W0 W1 …`.
    fn numbered_words(n: usize) -> String {
        (0..n)
            .map(|i| format!("W{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Candidates for every one-word span of a window of `n_words`, for
    /// `n_labels` labels, all scoring 0.01 but `scores`' `((label, word),
    /// score)`.
    fn word_candidates(
        n_words: usize,
        n_labels: usize,
        scores: &[((usize, usize), f32)],
    ) -> Candidates {
        let spans: Vec<(i64, i64)> = (0..n_words as i64).map(|i| (i, i + 1)).collect();
        candidates(n_labels, &spans, scores, &[])
    }

    #[test]
    fn find_spans_reads_overlapping_windows_of_lowercased_words_and_maps_spans_back() {
        let text = format!("{}.", numbered_words(1000));
        let mut calls = Vec::new();

        let spans = find_spans(&text, 2, 0.5, usize::MAX, |words| {
            calls.push(
                words
                    .iter()
                    .map(|word| word.to_string())
                    .collect::<Vec<_>>(),
            );
            // The first word of each window for label 1; the second window
            // also gets its last word for label 0.
            let scores: &[_] = match calls.len() {
                1 => &[((1, 0), 0.6)],
                2 => &[((1, 0), 0.7), ((0, 383), 0.9)],
                _ => &[((1, 0), 0.8)],
            };
            Ok(word_candidates(words.len(), 2, scores))
        })
        .unwrap();

        let firsts: Vec<_> = calls.iter().map(|call| call[0].as_str()).collect();
        let lens: Vec<_> = calls.iter().map(Vec::len).collect();
        assert_eq!(firsts, ["w0", "w320", "w640"]);
        // 1000 words and the final period.
        assert_eq!(lens, [384, 384, 361]);
        let texts: Vec<_> = spans
            .iter()
            .map(|span| (span.label, &text[span.bytes.clone()]))
            .collect();
        assert_eq!(texts, [(0, "W703"), (1, "W640"), (1, "W320"), (1, "W0")]);
    }

    #[test]
    fn find_spans_ends_a_text_with_a_period_but_finds_no_span_in_it() {
        let text = "Total 12";
        let mut read = Vec::new();

        let spans = find_spans(text, 1, 0.5, usize::MAX, |words| {
            read.extend(words.iter().map(|word| word.to_string()));
            // "12", then "12 .", then ".".
            Ok(candidates(
                1,
                &[(1, 2), (1, 3), (2, 3)],
                &[((0, 0), 0.6), ((0, 1), 0.9), ((0, 2), 0.9)],
                &[],
            ))
        })
        .unwrap();

        assert_eq!(read, ["total", "12", "."]);
        assert_spans(&spans, &[(0, 6..8, 0.6)]);

        for text in ["Total 12.", "Total 12!", "Total 12?"] {
            let mut read = Vec::new();
            find_spans(text, 1, 0.5, usize::MAX, |words| {
                read.extend(words.iter().map(|word| word.to_string()));
                Ok(word_candidates(words.len(), 1, &[]))
            })
            .unwrap();

            assert_eq!(read.len(), 3, "{text:?}: {read:?}");
        }
    }

    #[test]
    fn find_spans_reads_only_the_first_max_words() {
        let text = numbered_words(500);
        let mut read = Vec::new();

        find_spans(&text, 1, 0.5, 400, |words| {
            read.push((words[0].to_string(), words.len()));
            Ok(word_candidates(words.len(), 1, &[]))
        })
        .unwrap();

        assert_eq!(read, [("w0".to_string(), 384), ("w320".to_string(), 80)]);
    }

    #[test]
    fn find_spans_returns_the_best_first_across_windows() {
        let text = numbered_words(400);
        let mut call = 0;

        let spans = find_spans(&text, 1, 0.1, usize::MAX, |words| {
            call += 1;
            let scores: &[_] = if call == 1 {
                &[((0, 0), 0.3), ((0, 5), 0.9)]
            } else {
                &[((0, 0), 0.6)]
            };
            Ok(word_candidates(words.len(), 1, scores))
        })
        .unwrap();

        let scores: Vec<_> = spans
            .iter()
            .map(|span| (span.score * 10.0).round())
            .collect();
        assert_eq!(scores, [9.0, 6.0, 3.0]);
    }

    #[test]
    fn find_spans_never_runs_the_model_without_a_word_or_a_label() {
        let never = |_: &[&str]| -> Result<Candidates> { panic!("ran the model") };

        assert!(
            find_spans(" \n ", 1, 0.5, usize::MAX, never)
                .unwrap()
                .is_empty()
        );
        assert!(
            find_spans("text", 0, 0.5, usize::MAX, never)
                .unwrap()
                .is_empty()
        );
        assert!(find_spans("text", 1, 0.5, 0, never).unwrap().is_empty());
    }

    #[test]
    fn find_spans_fails_with_context_on_candidates_of_the_wrong_shape() {
        let err = find_spans("a b", 1, 0.5, usize::MAX, |words| {
            Ok(word_candidates(words.len(), 2, &[]))
        })
        .unwrap_err();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
        assert!(err.to_string().contains("0..3"), "{err}");
    }

    #[test]
    fn new_runs_on_at_most_four_threads() {
        let gliner = OnnxGliner::new(
            Arc::new(ModelStore::new("/models".into())),
            Duration::from_secs(60),
        );

        assert!((1..=MAX_THREADS).contains(&gliner.threads));
    }

    const IDLE: Duration = Duration::from_secs(60);

    /// A slot holding a loaded stand-in model.
    fn loaded_slot() -> Arc<Mutex<Slot<()>>> {
        Arc::new(Mutex::new(Slot {
            loaded: Some(Arc::new(())),
            ..Slot::default()
        }))
    }

    /// Lets every task woken by now run.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_model_is_unloaded_once_released_for_the_idle_timeout() {
        let slot = loaded_slot();

        drop(hold(&slot, IDLE));
        tokio::time::advance(IDLE - Duration::from_millis(1)).await;
        settle().await;
        assert!(lock(&slot).loaded.is_some());

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert!(lock(&slot).loaded.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_model_is_never_unloaded() {
        let slot = loaded_slot();
        let run = hold(&slot, IDLE);

        // Calls come and go while the run holds it.
        drop(hold(&slot, IDLE));
        tokio::time::advance(IDLE * 10).await;
        settle().await;
        assert!(lock(&slot).loaded.is_some());

        drop(run);
        tokio::time::advance(IDLE).await;
        settle().await;
        assert!(lock(&slot).loaded.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn using_a_model_again_restarts_its_idle_timeout() {
        let slot = loaded_slot();

        drop(hold(&slot, IDLE));
        tokio::time::advance(IDLE / 2).await;
        drop(hold(&slot, IDLE));
        tokio::time::advance(IDLE / 2).await;
        settle().await;
        assert!(lock(&slot).loaded.is_some());

        tokio::time::advance(IDLE / 2).await;
        settle().await;
        assert!(lock(&slot).loaded.is_none());
    }

    #[test]
    fn a_model_released_outside_a_runtime_stays_loaded() {
        let slot = loaded_slot();

        drop(hold(&slot, Duration::ZERO));

        assert!(lock(&slot).loaded.is_some());
        assert_eq!(lock(&slot).holds, 0);
    }

    /// A store whose models directory is a file: `ensure` can't create it,
    /// so fails without touching the network.
    fn unusable_models() -> (tempfile::NamedTempFile, Arc<ModelStore>) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = Arc::new(ModelStore::new(file.path().to_path_buf()));
        (file, store)
    }

    #[tokio::test]
    async fn spans_fails_and_can_be_retried_when_the_model_cant_be_fetched() {
        let (_file, models) = unusable_models();
        let gliner = OnnxGliner::new(models, Duration::from_secs(60));
        let spans = || gliner.spans("Total : 12 €".into(), vec![label("total", None)], 0.5, 100);

        let err = spans().await.unwrap_err();
        assert!(err.has_context());
        assert!(gliner.slot().loaded.is_none());

        let err = spans().await.unwrap_err();
        assert!(err.has_context());
    }

    #[tokio::test]
    async fn load_fails_and_can_be_retried_when_the_model_cant_be_fetched() {
        let (_file, models) = unusable_models();
        let gliner = OnnxGliner::new(models, Duration::from_secs(60));

        let err = gliner.load().await.unwrap_err();
        assert!(err.has_context());
        assert!(gliner.slot().loaded.is_none());
        assert_eq!(gliner.slot().holds, 0);

        let err = gliner.load().await.unwrap_err();
        assert!(err.has_context());
    }

    #[tokio::test]
    async fn spans_never_fetches_the_model_with_nothing_to_look_for() {
        let (_file, models) = unusable_models();
        let gliner = OnnxGliner::new(models, Duration::from_secs(60));
        let labels = || vec![label("total", None)];

        for (text, labels, max_words) in [
            ("Total : 12 €", vec![], 100),
            (" \n\t", labels(), 100),
            ("Total : 12 €", labels(), 0),
        ] {
            let spans = gliner.spans(text.into(), labels, 0.5, max_words).await;

            assert!(spans.unwrap().is_empty(), "{text:?}");
        }
    }

    /// The real model's store: `FYDE_TEST_MODELS_DIR` when set, to reuse a
    /// download across runs, else the returned temporary directory.
    fn real_models() -> (tempfile::TempDir, Arc<ModelStore>) {
        let temp = tempfile::tempdir().unwrap();
        let dir = std::env::var_os("FYDE_TEST_MODELS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| temp.path().to_path_buf());
        (temp, Arc::new(ModelStore::new(dir)))
    }

    /// A synthetic invoice, every name and number made up.
    const INVOICE: &str = "FACTURE N° FA-2024-0117\n\
        Date de facture : 14 mars 2024\n\
        Atelier Exemple SARL, 12 rue des Lilas, 69000 Lyon\n\
        Client : Camille Martin\n\
        Désignation : Réparation de vélo, main d'œuvre 2 h\n\
        Total HT : 150,00 €\n\
        TVA 20 % : 30,00 €\n\
        Montant total TTC : 180,00 €\n\
        Payable à réception par virement.";

    /// Downloads GLiNER2.5 multi (see [`real_models`]) and looks for the
    /// total and date of a synthetic French invoice, with English labels.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads a 1.1 GB model from Hugging Face"]
    async fn gliner2_5_finds_the_total_of_an_invoice() {
        let (_temp, models) = real_models();
        let gliner = OnnxGliner::new(models, Duration::from_secs(60));

        let spans = gliner
            .spans(
                INVOICE.to_string(),
                vec![
                    label("total amount including tax", None),
                    label("invoice date", Some("date the invoice was issued")),
                ],
                0.3,
                usize::MAX,
            )
            .await
            .unwrap();

        let found: Vec<_> = spans
            .iter()
            .map(|span| (span.label, &INVOICE[span.bytes.clone()], span.score))
            .collect();
        eprintln!("{found:?}");
        let best = |label| {
            found
                .iter()
                .find(|(l, ..)| *l == label)
                .map(|(_, text, _)| *text)
        };
        assert_eq!(best(0), Some("180,00 €"));
        assert_eq!(best(1), Some("14 mars 2024"));
        assert!(found.windows(2).all(|pair| pair[0].2 >= pair[1].2));
    }

    /// Like [`gliner2_5_finds_the_total_of_an_invoice`], with the total
    /// pushed past the first window by a long preamble.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads a 1.1 GB model from Hugging Face"]
    async fn gliner2_5_finds_the_total_of_an_invoice_past_the_first_window() {
        let (_temp, models) = real_models();
        let gliner = OnnxGliner::new(models, Duration::from_secs(60));
        let preamble = "Conditions générales : les marchandises voyagent aux risques du \
            destinataire et restent la propriété du vendeur jusqu'au paiement complet. "
            .repeat(30);
        let text = format!("{preamble}\n{INVOICE}");
        assert!(split_words(&preamble).len() > WINDOW);

        let spans = gliner
            .spans(
                text.clone(),
                vec![label("total amount including tax", None)],
                0.3,
                usize::MAX,
            )
            .await
            .unwrap();

        let found: Vec<_> = spans
            .iter()
            .map(|span| (&text[span.bytes.clone()], span.score))
            .collect();
        eprintln!("{found:?}");
        assert_eq!(found.first().map(|(text, _)| *text), Some("180,00 €"));
        assert!(spans[0].bytes.start > preamble.len());
    }
}
