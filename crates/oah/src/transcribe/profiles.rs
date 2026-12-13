//! Declarative provider audio profiles controlling chunk sizing, compressed upload encoding,
//! concurrency, RPM pacing, and Files API usage.

use crate::ai::Provider;
use crate::config;

const MIB: u64 = 1024 * 1024;

/// Audio container and codec used when encoding pipeline chunks for upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadCodec {
    OpusOgg,
    Mp3,
    Wav,
}

impl UploadCodec {
    pub fn extension(self) -> &'static str {
        match self {
            Self::OpusOgg => "ogg",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
        }
    }
}

/// Per-(provider, model) audio chunking, encoding, and rate-control defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioProfile {
    pub target_chunk_secs: u64,
    pub max_chunk_secs: u64,
    pub max_bytes: u64,
    pub upload_codec: UploadCodec,
    pub upload_bitrate_kbps: u32,
    pub default_concurrency: usize,
    pub max_rpm: Option<u32>,
    pub use_files_api: bool,
    pub supports_long_native: bool,
}

impl AudioProfile {
    /// Applies optional environment overrides (`AUDIO_PIPELINE_TARGET_CHUNK_SECS` and
    /// `AUDIO_PIPELINE_MAX_CHUNK_SECS`) when present, keeping `target <= max`.
    pub fn with_env_overrides(mut self) -> Self {
        let env_max = config::number(
            "AUDIO_PIPELINE_MAX_CHUNK_SECS",
            self.max_chunk_secs,
            15,
            3600,
        )
        .unwrap_or(self.max_chunk_secs);
        let env_target = config::number(
            "AUDIO_PIPELINE_TARGET_CHUNK_SECS",
            self.target_chunk_secs,
            10,
            3600,
        )
        .unwrap_or(self.target_chunk_secs);
        self.max_chunk_secs = env_max;
        self.target_chunk_secs = env_target.min(env_max);
        self
    }
}

/// Resolves the declarative audio profile for a configured provider and transcription model.
pub fn resolve(provider: &Provider, model: &str) -> AudioProfile {
    let name = provider.name.as_str();
    let base = provider.base_url.to_ascii_lowercase();
    let model_lc = model.trim().to_ascii_lowercase();

    if name == "Google Gemini" {
        let modern = model_lc.contains("transcribe")
            || model_lc.starts_with("gemini-3")
            || model_lc.starts_with("gemini-4");
        return AudioProfile {
            target_chunk_secs: if modern { 1500 } else { 1200 },
            max_chunk_secs: 1800,
            max_bytes: 100 * MIB,
            upload_codec: UploadCodec::OpusOgg,
            upload_bitrate_kbps: 32,
            default_concurrency: 2,
            max_rpm: Some(30),
            use_files_api: true,
            supports_long_native: true,
        };
    }

    if name == "ElevenLabs" {
        return AudioProfile {
            target_chunk_secs: 2700,
            max_chunk_secs: 3600,
            max_bytes: 128 * MIB,
            upload_codec: UploadCodec::Mp3,
            upload_bitrate_kbps: 48,
            default_concurrency: 2,
            max_rpm: Some(20),
            use_files_api: false,
            supports_long_native: true,
        };
    }

    if name == "Ollama" || base.contains(":11434") {
        return AudioProfile {
            target_chunk_secs: 240,
            max_chunk_secs: 300,
            max_bytes: 50 * MIB,
            upload_codec: UploadCodec::Wav,
            upload_bitrate_kbps: 256,
            default_concurrency: 1,
            max_rpm: None,
            use_files_api: false,
            supports_long_native: false,
        };
    }

    if name == "Groq" || base.contains("groq.com") {
        return AudioProfile {
            target_chunk_secs: 600,
            max_chunk_secs: 720,
            max_bytes: 24 * MIB,
            upload_codec: UploadCodec::OpusOgg,
            upload_bitrate_kbps: 32,
            default_concurrency: 1,
            max_rpm: Some(15),
            use_files_api: false,
            supports_long_native: false,
        };
    }

    if name == "SiliconFlow (China)" || base.contains("siliconflow") {
        let short_window = model_lc.contains("sensevoice")
            || model_lc.contains("telespeech")
            || model_lc.contains("xingchen");
        return AudioProfile {
            target_chunk_secs: if short_window { 150 } else { 300 },
            max_chunk_secs: if short_window { 240 } else { 360 },
            max_bytes: 24 * MIB,
            upload_codec: UploadCodec::Mp3,
            upload_bitrate_kbps: 48,
            default_concurrency: 2,
            max_rpm: Some(30),
            use_files_api: false,
            supports_long_native: false,
        };
    }

    if name == "OpenAI" || base.contains("api.openai.com") {
        if model_lc.starts_with("gpt-4o") {
            return AudioProfile {
                target_chunk_secs: 720,
                max_chunk_secs: 900,
                max_bytes: 24 * MIB,
                upload_codec: UploadCodec::Mp3,
                upload_bitrate_kbps: 48,
                default_concurrency: 2,
                max_rpm: Some(50),
                use_files_api: false,
                supports_long_native: false,
            };
        }
        return AudioProfile {
            target_chunk_secs: 900,
            max_chunk_secs: 1200,
            max_bytes: 24 * MIB,
            upload_codec: UploadCodec::Mp3,
            upload_bitrate_kbps: 48,
            default_concurrency: 3,
            max_rpm: Some(50),
            use_files_api: false,
            supports_long_native: false,
        };
    }

    if name == "OpenRouter" || provider.preset().is_some_and(|p| p.chat_transcription) {
        return AudioProfile {
            target_chunk_secs: 300,
            max_chunk_secs: 420,
            max_bytes: 15 * MIB,
            upload_codec: UploadCodec::Mp3,
            upload_bitrate_kbps: 32,
            default_concurrency: 2,
            max_rpm: Some(30),
            use_files_api: false,
            supports_long_native: false,
        };
    }

    // Together AI, Mistral Voxtral, LM Studio, and Custom endpoints.
    AudioProfile {
        target_chunk_secs: 600,
        max_chunk_secs: 720,
        max_bytes: 24 * MIB,
        upload_codec: UploadCodec::Mp3,
        upload_bitrate_kbps: 48,
        default_concurrency: 2,
        max_rpm: None,
        use_files_api: false,
        supports_long_native: false,
    }
}

/// Resolves the provider profile with optional environment chunk-size overrides applied.
pub fn resolve_with_env(provider: &Provider, model: &str) -> AudioProfile {
    resolve(provider, model).with_env_overrides()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov(name: &str, base_url: &str) -> Provider {
        Provider {
            id: "p".into(),
            name: name.into(),
            base_url: base_url.into(),
            api_key: "k".into(),
            ..Default::default()
        }
    }

    #[test]
    fn provider_audio_profile_routing_matrix() {
        let gemini = resolve(
            &prov(
                "Google Gemini",
                "https://generativelanguage.googleapis.com/v1beta",
            ),
            "gemini-3.5-transcribe",
        );
        assert!(gemini.use_files_api);
        assert!(gemini.supports_long_native);
        assert_eq!(gemini.upload_codec, UploadCodec::OpusOgg);
        assert_eq!(gemini.upload_bitrate_kbps, 32);
        assert!((1200..=1800).contains(&gemini.target_chunk_secs));
        assert!((1..=2).contains(&gemini.default_concurrency));

        let eleven = resolve(
            &prov("ElevenLabs", "https://api.elevenlabs.io/v1"),
            "scribe_v2",
        );
        assert!(eleven.supports_long_native);
        assert!(!eleven.use_files_api);
        assert_eq!(eleven.upload_codec, UploadCodec::Mp3);
        assert!((1800..=3600).contains(&eleven.target_chunk_secs));
        assert_eq!(eleven.max_bytes, 128 * MIB);
        assert!((1..=2).contains(&eleven.default_concurrency));

        let openai_4o = resolve(
            &prov("OpenAI", "https://api.openai.com/v1"),
            "gpt-4o-transcribe",
        );
        assert_eq!(openai_4o.upload_codec, UploadCodec::Mp3);
        assert!(openai_4o.max_chunk_secs <= 900);
        assert!(openai_4o.max_bytes <= 25 * MIB);
        assert!((2..=3).contains(&openai_4o.default_concurrency));

        let openai_whisper = resolve(&prov("OpenAI", "https://api.openai.com/v1"), "whisper-1");
        assert_eq!(openai_whisper.upload_codec, UploadCodec::Mp3);
        assert!(openai_whisper.max_chunk_secs <= 1200);
        assert!((2..=3).contains(&openai_whisper.default_concurrency));

        let groq = resolve(
            &prov("Groq", "https://api.groq.com/openai/v1"),
            "whisper-large-v3-turbo",
        );
        assert_eq!(groq.upload_codec, UploadCodec::OpusOgg);
        assert_eq!(groq.upload_bitrate_kbps, 32);
        assert_eq!(groq.default_concurrency, 1);
        assert!(groq.max_rpm.is_some_and(|r| (12..=15).contains(&r)));
        assert!((600..=720).contains(&groq.target_chunk_secs));

        let sf_short = resolve(
            &prov("SiliconFlow (China)", "https://api.siliconflow.cn/v1"),
            "FunAudioLLM/SenseVoiceSmall",
        );
        assert_eq!(sf_short.upload_codec, UploadCodec::Mp3);
        assert!((120..=180).contains(&sf_short.target_chunk_secs));
        assert_eq!(sf_short.max_chunk_secs, 240);
        assert_eq!(sf_short.default_concurrency, 2);

        let sf_tele = resolve(
            &prov("SiliconFlow (China)", "https://api.siliconflow.cn/v1"),
            "TeleAI/TeleSpeechASR",
        );
        assert_eq!(sf_tele.max_chunk_secs, 240);

        let sf_generic = resolve(
            &prov("SiliconFlow (China)", "https://api.siliconflow.cn/v1"),
            "openai/whisper-large-v3",
        );
        assert_eq!(sf_generic.target_chunk_secs, 300);

        let together = resolve(
            &prov("Together AI", "https://api.together.xyz/v1"),
            "openai/whisper-large-v3",
        );
        assert_eq!(together.upload_codec, UploadCodec::Mp3);
        assert_eq!(together.target_chunk_secs, 600);
        assert_eq!(together.default_concurrency, 2);

        let mistral = resolve(
            &prov("Custom", "https://api.mistral.ai/v1"),
            "voxtral-mini-latest",
        );
        assert_eq!(mistral.upload_codec, UploadCodec::Mp3);
        assert_eq!(mistral.target_chunk_secs, 600);
        assert_eq!(mistral.default_concurrency, 2);

        let ollama = resolve(&prov("Ollama", "http://localhost:11434/v1"), "whisper");
        assert_eq!(ollama.upload_codec, UploadCodec::Wav);
        assert!((180..=300).contains(&ollama.target_chunk_secs));
        assert_eq!(ollama.default_concurrency, 1);
    }
}
