//! Bridge between transcribe.cpp (GGUF models on ggml) and our
//! `SpeechEngine` trait — the single engine path for every model family.
//!
//! Only compiled when the `engine` feature is enabled.
//!
//! An active engine stream is self-referential (`Stream<'a>` mutably
//! borrows its `Session`), so it lives in an ouroboros cell that owns the
//! session for the duration of the stream and gives it back on finalize.

use std::path::{Path, PathBuf};

use ouroboros::self_referencing;
use transcribe_cpp::{
    Backend, Itn, Model, ModelOptions, RunExtension, RunOptions, Session, Stream, StreamOptions,
    Task, TimestampKind, Transcript, WhisperRunOptions,
};

use crate::engine::traits::*;
use crate::error::AsrError;

#[self_referencing]
struct ActiveStream {
    session: Session,
    #[borrows(mut session)]
    #[not_covariant]
    stream: Stream<'this>,
}

pub struct TranscribeBridge {
    model: Model,
    model_id: String,
    backend: String,
    is_whisper: bool,
    caps: EngineCapabilities,
    /// Idle session, reused across runs. `None` while a stream is active
    /// (the session is then owned by `stream`).
    session: Option<Session>,
    stream: Option<ActiveStream>,
}

impl TranscribeBridge {
    pub fn load(
        model_id: &str,
        model_path: &Path,
        backend: EngineBackend,
    ) -> Result<Self, AsrError> {
        let options = ModelOptions {
            backend: match backend {
                EngineBackend::Auto => Backend::Auto,
                EngineBackend::Cpu => Backend::Cpu,
                EngineBackend::Cuda => Backend::Cuda,
            },
            // None = let the backend choose.
            device: None,
            // Copy weights in: eval's resident-set probe measures them at load,
            // and a custom GGUF overwritten in place cannot SIGBUS the process.
            no_mmap: true,
            ..Default::default()
        };
        let model =
            Model::load_with(model_path, &options).map_err(|e| AsrError::InferenceFailed {
                model_id: model_id.to_string(),
                detail: format!("failed to load model: {e}"),
            })?;

        let c = model
            .capabilities()
            .map_err(|e| AsrError::InferenceFailed {
                model_id: model_id.to_string(),
                detail: format!("failed to read model capabilities: {e}"),
            })?;
        let caps = EngineCapabilities {
            name: {
                let variant = model.variant();
                if variant.is_empty() {
                    model.arch()
                } else {
                    variant
                }
            },
            languages: c.languages,
            supports_translation: c.supports_translate,
            supports_streaming: c.supports_streaming,
            max_audio_ms: c.max_audio_ms,
        };
        let session = model.session().map_err(|e| AsrError::InferenceFailed {
            model_id: model_id.to_string(),
            detail: format!("failed to create session: {e}"),
        })?;

        Ok(Self {
            is_whisper: model.arch() == "whisper",
            backend: model.backend(),
            model,
            model_id: model_id.to_string(),
            caps,
            session: Some(session),
            stream: None,
        })
    }

    fn build_run_options(&self, options: &TranscribeOptions) -> RunOptions {
        let language = resolve_language(options.language.as_deref(), &self.caps.languages);
        if let Some(want) = options.language.as_deref()
            && language.is_none()
        {
            tracing::warn!(
                model_id = %self.model_id,
                language = %want,
                "language hint not in the model's declared set; falling back to the model's own choice",
            );
        }
        // Whisper's run extension is the only prompt delivery path today.
        if options.initial_prompt.is_some() && !self.is_whisper {
            tracing::warn!(
                model_id = %self.model_id,
                "initial_prompt ignored: only the whisper family accepts a prompt extension",
            );
        }
        RunOptions {
            task: if options.translate {
                Task::Translate
            } else {
                Task::Transcribe
            },
            timestamps: match options.timestamps {
                Timestamps::None => TimestampKind::None,
                Timestamps::Auto => TimestampKind::Auto,
                Timestamps::Segment => TimestampKind::Segment,
                Timestamps::Word => TimestampKind::Word,
            },
            itn: match options.itn {
                None => Itn::Default,
                Some(true) => Itn::On,
                Some(false) => Itn::Off,
            },
            language,
            family: match (&options.initial_prompt, self.is_whisper) {
                (Some(prompt), true) => Some(RunExtension::Whisper(WhisperRunOptions {
                    initial_prompt: Some(prompt.clone()),
                    ..Default::default()
                })),
                _ => None,
            },
            ..Default::default()
        }
    }

    fn ensure_session(&mut self) -> Result<&mut Session, AsrError> {
        if self.session.is_none() {
            let session = self
                .model
                .session()
                .map_err(|e| AsrError::InferenceFailed {
                    model_id: self.model_id.clone(),
                    detail: format!("failed to create session: {e}"),
                })?;
            self.session = Some(session);
        }
        Ok(self.session.as_mut().expect("session just ensured"))
    }

    /// Tear down any active stream and recover its session.
    fn end_stream(&mut self) {
        if let Some(active) = self.stream.take() {
            // Dropping the dependent `Stream` runs its reset; the session
            // comes back for reuse.
            self.session = Some(active.into_heads().session);
        }
    }
}

/// Strip a BCP-47 code down to its base language subtag ("zh-TW" -> "zh").
fn base_code(code: &str) -> String {
    code.split(['-', '_'])
        .next()
        .unwrap_or(code)
        .to_ascii_lowercase()
}

/// Map a caller's language hint onto a code the loaded model declares.
///
/// The engine matches `run_params.language` against the model's own declared
/// list literally, and GGUFs declare that list in different shapes: base codes
/// ("zh", "en") for SenseVoice, region-tagged BCP-47 ("zh-CN", "en-US") for
/// Nemotron. A hint that survives as the wrong shape is a hard
/// `UNSUPPORTED_LANGUAGE` failure, so match on the base subtag and hand back
/// the declared spelling. `None` means "no usable hint" — the model picks.
fn resolve_language(requested: Option<&str>, declared: &[String]) -> Option<String> {
    let want = requested?;
    // Language-agnostic model: nothing to match against. Base code is what
    // these backends have always been given.
    if declared.is_empty() {
        return Some(base_code(want));
    }
    declared
        .iter()
        .find(|d| d.eq_ignore_ascii_case(want))
        .or_else(|| declared.iter().find(|d| base_code(d) == base_code(want)))
        .cloned()
}

/// The exact `transcribe-cpp` version this build links against.
///
/// This file is the only binding to the crate, so a dependency bump
/// lands here anyway; `the_pinned_version_matches_cargo_toml` fails the
/// build if the two ever disagree.
pub const TRANSCRIBE_CPP_VERSION: &str = "0.6.0";

fn map_engine_err(model_id: &str, max_audio_ms: i64, e: transcribe_cpp::Error) -> AsrError {
    use transcribe_cpp::Error as E;
    match e {
        E::InputTooLong(_) => AsrError::InputTooLong {
            model_id: model_id.to_string(),
            max_audio_ms,
        },
        E::Unsupported(detail) | E::InvalidArgument(detail) | E::NotImplemented(detail) => {
            AsrError::ProtocolError { detail }
        }
        other => AsrError::InferenceFailed {
            model_id: model_id.to_string(),
            detail: other.to_string(),
        },
    }
}

/// Map a one-shot run's result. A decode stopped early — at the generation
/// budget, or because the output began repeating — still carries a valid
/// prefix, so it is a truncated transcript, not a failure.
fn run_outcome(
    model_id: &str,
    max_audio_ms: i64,
    result: Result<Transcript, transcribe_cpp::Error>,
) -> Result<TranscriptionResult, AsrError> {
    use transcribe_cpp::Error as E;
    match result {
        Ok(t) => Ok(convert_transcript(t, false)),
        Err(
            E::OutputTruncated {
                partial: Some(partial),
                ..
            }
            | E::OutputRepetition {
                partial: Some(partial),
                ..
            },
        ) => Ok(convert_transcript(*partial, true)),
        Err(e) => Err(map_engine_err(model_id, max_audio_ms, e)),
    }
}

fn convert_transcript(t: Transcript, truncated: bool) -> TranscriptionResult {
    fn span(t0_ms: i64, t1_ms: i64, text: String) -> TranscriptionSegment {
        TranscriptionSegment {
            start: t0_ms as f32 / 1000.0,
            end: t1_ms as f32 / 1000.0,
            text,
        }
    }
    TranscriptionResult {
        text: t.text,
        raw_text: t.raw_text,
        language: t.language,
        segments: t
            .segments
            .into_iter()
            .map(|s| span(s.t0_ms, s.t1_ms, s.text))
            .collect(),
        words: t
            .words
            .into_iter()
            .map(|w| span(w.t0_ms, w.t1_ms, w.text))
            .collect(),
        truncated,
    }
}

impl SpeechEngine for TranscribeBridge {
    fn capabilities(&self) -> EngineCapabilities {
        self.caps.clone()
    }

    fn device(&self) -> &str {
        &self.backend
    }

    fn transcribe(
        &mut self,
        samples: &[f32],
        options: &TranscribeOptions,
    ) -> Result<TranscriptionResult, AsrError> {
        // A pool slot never interleaves a run with a stream; recover the
        // session defensively if a stream was left behind.
        self.end_stream();
        let run = self.build_run_options(options);
        let (model_id, max_audio_ms) = (self.model_id.clone(), self.caps.max_audio_ms);
        let session = self.ensure_session()?;
        run_outcome(&model_id, max_audio_ms, session.run(samples, &run))
    }

    fn stream_begin(&mut self, options: &TranscribeOptions) -> Result<(), AsrError> {
        if !self.caps.supports_streaming {
            return Err(AsrError::StreamingUnsupported);
        }
        self.end_stream();
        // Take (or create) the idle session; it lives inside the stream
        // cell until finalize/reset.
        self.ensure_session()?;
        let session = self.session.take().expect("session just ensured");
        let run = self.build_run_options(options);
        let stream_opts = StreamOptions::default();
        let active = ActiveStreamTryBuilder {
            session,
            stream_builder: |session: &mut Session| session.stream(&run, &stream_opts),
        }
        .try_build()
        .map_err(|e| map_engine_err(&self.model_id, self.caps.max_audio_ms, e))?;
        self.stream = Some(active);
        Ok(())
    }

    fn stream_feed(&mut self, samples: &[f32]) -> Result<StreamSnapshot, AsrError> {
        let Some(active) = self.stream.as_mut() else {
            return Err(AsrError::StreamProtocol {
                detail: "no active stream".to_string(),
            });
        };
        let fed = active.with_stream_mut(|stream| {
            let update = stream.feed(samples)?;
            Ok::<_, transcribe_cpp::Error>((update, stream.text()))
        });
        match fed {
            Ok((update, text)) => Ok(StreamSnapshot {
                display: text.display(),
                committed: text.committed,
                tentative: text.tentative,
                revision: update.revision,
            }),
            Err(e) => {
                self.end_stream();
                Err(map_engine_err(&self.model_id, self.caps.max_audio_ms, e))
            }
        }
    }

    fn stream_finalize(&mut self) -> Result<TranscriptionResult, AsrError> {
        let Some(mut active) = self.stream.take() else {
            return Err(AsrError::StreamProtocol {
                detail: "no active stream".to_string(),
            });
        };
        let finalized = active.with_stream_mut(|stream| {
            stream.finalize()?;
            Ok::<_, transcribe_cpp::Error>(stream.snapshot())
        });
        // Recover the session either way; truncation is reported there.
        let session = active.into_heads().session;
        let truncated = session.was_truncated();
        self.session = Some(session);
        match finalized {
            Ok(transcript) => Ok(convert_transcript(transcript, truncated)),
            Err(e) => Err(map_engine_err(&self.model_id, self.caps.max_audio_ms, e)),
        }
    }

    fn stream_reset(&mut self) {
        self.end_stream();
    }
}

/// Create a `SharedEngineFactory` for a GGUF model file.
pub fn transcribe_factory(
    model_id: String,
    model_path: PathBuf,
    backend: EngineBackend,
) -> crate::engine::manager::SharedEngineFactory {
    std::sync::Arc::new(move || {
        let bridge = TranscribeBridge::load(&model_id, &model_path, backend)?;
        Ok(Box::new(bridge) as Box<dyn SpeechEngine>)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|c| c.to_string()).collect()
    }

    /// Region-tagged declaration (Nemotron): a base-code hint must be widened
    /// to the declared spelling, not passed through as-is.
    #[test]
    fn widens_base_hint_to_a_region_tagged_declaration() {
        let d = declared(&["en-US", "en-GB", "zh-CN", "ja-JP"]);
        assert_eq!(resolve_language(Some("en"), &d), Some("en-US".into()));
        assert_eq!(resolve_language(Some("zh"), &d), Some("zh-CN".into()));
    }

    /// The failing case from the field: HA sends zh-TW, the model declares
    /// only zh-CN. Same base subtag, so it resolves instead of hard-failing.
    #[test]
    fn maps_a_sibling_region_onto_the_declared_one() {
        let d = declared(&["en-US", "zh-CN"]);
        assert_eq!(resolve_language(Some("zh-TW"), &d), Some("zh-CN".into()));
    }

    /// Base-code declaration (SenseVoice): a region-tagged hint narrows.
    #[test]
    fn narrows_a_region_hint_to_a_base_declaration() {
        let d = declared(&["zh", "en", "ja"]);
        assert_eq!(resolve_language(Some("zh-TW"), &d), Some("zh".into()));
        assert_eq!(resolve_language(Some("en"), &d), Some("en".into()));
    }

    #[test]
    fn prefers_an_exact_match_over_a_base_match() {
        let d = declared(&["en-GB", "en-US"]);
        assert_eq!(resolve_language(Some("en-US"), &d), Some("en-US".into()));
    }

    #[test]
    fn matches_case_insensitively() {
        let d = declared(&["zh-CN"]);
        assert_eq!(resolve_language(Some("ZH-cn"), &d), Some("zh-CN".into()));
    }

    /// No match must drop the hint — the model autodetects rather than the
    /// whole transcription failing with UNSUPPORTED_LANGUAGE.
    #[test]
    fn drops_a_hint_the_model_does_not_declare() {
        let d = declared(&["en-US", "zh-CN"]);
        assert_eq!(resolve_language(Some("ko"), &d), None);
    }

    /// Empty declaration = language-agnostic model; keep the historical
    /// base-code behaviour rather than inventing a passthrough.
    #[test]
    fn falls_back_to_the_base_code_when_nothing_is_declared() {
        assert_eq!(resolve_language(Some("zh-TW"), &[]), Some("zh".into()));
    }

    #[test]
    fn no_hint_stays_no_hint() {
        assert_eq!(resolve_language(None, &declared(&["en-US"])), None);
    }
}

#[cfg(test)]
mod run_outcome_tests {
    use super::*;
    use transcribe_cpp::Error as E;

    fn transcript(text: &str) -> Box<Transcript> {
        Box::new(Transcript {
            text: text.to_string(),
            ..Transcript::default()
        })
    }

    fn outcome(result: Result<Transcript, E>) -> Result<TranscriptionResult, AsrError> {
        run_outcome("m", 30_000, result)
    }

    #[test]
    fn a_finished_run_is_not_truncated() {
        let r = outcome(Ok(*transcript("hello"))).unwrap();
        assert_eq!((r.text.as_str(), r.truncated), ("hello", false));
    }

    #[test]
    fn a_budget_stop_returns_its_prefix() {
        let r = outcome(Err(E::OutputTruncated {
            message: String::new(),
            partial: Some(transcript("hello")),
        }))
        .unwrap();
        assert_eq!((r.text.as_str(), r.truncated), ("hello", true));
    }

    /// The repetition guard keeps one copy of the loop; that is the
    /// transcript, not an inference failure.
    #[test]
    fn a_repetition_stop_returns_its_prefix() {
        let r = outcome(Err(E::OutputRepetition {
            message: String::new(),
            partial: Some(transcript("turn on the light")),
        }))
        .unwrap();
        assert_eq!((r.text.as_str(), r.truncated), ("turn on the light", true));
    }

    #[test]
    fn a_stop_without_a_prefix_is_a_failure() {
        let err = outcome(Err(E::OutputRepetition {
            message: "loop".to_string(),
            partial: None,
        }))
        .unwrap_err();
        assert!(matches!(err, AsrError::InferenceFailed { .. }));
    }
}

#[cfg(test)]
mod version_tests {
    use super::TRANSCRIBE_CPP_VERSION;

    /// The recorded version is a constant, so nothing stops it drifting
    /// from the dependency it claims to describe — except this.
    #[test]
    fn the_pinned_version_matches_cargo_toml() {
        let manifest = include_str!("../../Cargo.toml");
        let pin = manifest
            .lines()
            .find(|l| l.starts_with("transcribe-cpp ="))
            .expect("transcribe-cpp dependency present in Cargo.toml");
        assert!(
            pin.contains(&format!("\"={TRANSCRIBE_CPP_VERSION}\"")),
            "TRANSCRIBE_CPP_VERSION is {TRANSCRIBE_CPP_VERSION} but Cargo.toml pins: {pin}"
        );
    }
}
