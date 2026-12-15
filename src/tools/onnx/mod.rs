//! Hugging Face tokenizers for the on-device models (fetched by
//! `tools::models`), and the lock every model run takes turns on. The models
//! themselves run on `tools::tract`. Only translates errors: what to run, and
//! on which inputs, is up to the domain using them.

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use tokenizers::Tokenizer;

use crate::error::{ErrorContext, ErrorKind, Result};

/// Loads the Hugging Face `tokenizer.json` at `path`.
pub(crate) fn tokenizer(path: &Path) -> Result<Tokenizer> {
    Tokenizer::from_file(path)
        .map_err(ErrorKind::Tokenizer)
        .with_context(|| format!("failed to load the tokenizer {}", path.display()))
}

/// Held while a model runs (see [`exclusively`]).
static RUNNING: Mutex<()> = Mutex::new(());

/// Runs `inference` (one run of an on-device model: an embedding) once no
/// other model is running in this process, so they take turns rather than
/// run side by side. Each already caps its own threads to half the cores (at
/// most four). One run is short, so a search's query waits behind one at
/// most. Process-wide on purpose, since
/// the cores are: every [`crate::Client`] in the process shares it.
pub(crate) fn exclusively<T>(inference: impl FnOnce() -> T) -> T {
    // A run that panicked leaves nothing to repair: the lock guards no data.
    let _running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    inference()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    fn write_file(dir: &tempfile::TempDir, name: &str, content: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn exclusively_never_runs_two_inferences_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let running = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        exclusively(|| {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_micros(200));
                            running.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                });
            }
        });

        assert_eq!(most.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn exclusively_returns_the_inferences_result_and_survives_one_that_panicked() {
        let panicked = std::thread::spawn(|| exclusively(|| panic!("a model run panicked")));
        assert!(panicked.join().is_err());

        assert_eq!(exclusively(|| 42), 42);
    }

    #[test]
    fn tokenizer_loads_a_tokenizer_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            &dir,
            "tokenizer.json",
            br#"{
                "version": "1.0",
                "truncation": null,
                "padding": null,
                "added_tokens": [],
                "normalizer": null,
                "pre_tokenizer": {"type": "Whitespace"},
                "post_processor": null,
                "decoder": null,
                "model": {
                    "type": "WordLevel",
                    "vocab": {"[UNK]": 0, "hello": 1, "world": 2},
                    "unk_token": "[UNK]"
                }
            }"#,
        );

        let tokenizer = tokenizer(&path).unwrap();
        let encoding = tokenizer.encode("hello world again", false).unwrap();

        assert_eq!(encoding.get_ids(), &[1, 2, 0]);
    }

    #[test]
    fn tokenizer_fails_with_context_on_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "tokenizer.json", b"{ not json");

        let err = tokenizer(&path).unwrap_err();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
        assert!(err.to_string().contains("tokenizer.json"), "{err}");
    }
}
