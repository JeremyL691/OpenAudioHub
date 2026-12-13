use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Chat,
    GeminiChat,
    OpenAiAudio,
    AudioChat,
    OpenRouterStt,
    ElevenLabs,
    GeminiAudio,
    GeminiInteraction,
    GeminiTranscribe,
    OpenAiDiarized,
}

impl Protocol {
    pub fn is_audio(self) -> bool {
        !matches!(self, Self::Chat | Self::GeminiChat)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Preset,
    Catalog,
    Custom,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capability {
    pub model: String,
    pub protocol: Protocol,
    pub source: Source,
    pub discovered: bool,
    pub configured: bool,
    pub verified: bool,
    pub temperature: bool,
    pub temperature_without_reasoning: bool,
    pub completion_tokens: bool,
    pub reasoning: bool,
    pub language: bool,
    pub response_format: bool,
    pub text: bool,
    pub timestamps: bool,
    pub diarization: bool,
    pub encodings: Vec<String>,
    pub max_bytes: Option<u64>,
    pub max_duration_seconds: Option<u64>,
    pub context_window: Option<usize>,
}

impl Capability {
    pub fn preset(provider: &str, model: &str, audio: bool) -> Self {
        let protocol = if audio {
            let protocol_model = if provider == "Google Gemini" {
                model.trim_start_matches("models/")
            } else {
                model
            };
            match (provider, protocol_model) {
                ("Google Gemini", "gemini-3.5-transcribe") => Protocol::GeminiTranscribe,
                ("Google Gemini", model)
                    if model.starts_with("gemini-3") || model.starts_with("gemini-4") =>
                {
                    Protocol::GeminiInteraction
                }
                ("Google Gemini", _) => Protocol::GeminiAudio,
                ("ElevenLabs", _) => Protocol::ElevenLabs,
                ("OpenRouter", "openai/whisper-1" | "openai/whisper-large-v3") => {
                    Protocol::OpenRouterStt
                }
                ("OpenRouter", _) => Protocol::AudioChat,
                (_, model) if model.contains("diarize") => Protocol::OpenAiDiarized,
                _ => Protocol::OpenAiAudio,
            }
        } else if provider == "Google Gemini" {
            Protocol::GeminiChat
        } else {
            Protocol::Chat
        };
        Self::for_protocol(provider, model, protocol)
    }

    pub fn for_protocol(provider: &str, model: &str, protocol: Protocol) -> Self {
        use Protocol::*;
        let params = super::chat_parameters(model, None);
        let uses_chat_parameters = matches!(protocol, Chat | AudioChat);
        let model_id = model.rsplit('/').next().unwrap_or(model);
        let silicon = provider == "SiliconFlow (China)";
        let timestamps = match protocol {
            OpenAiAudio => {
                !silicon
                    && !model_id.starts_with("gpt-4o")
                    && model_id != "gpt-transcribe"
                    && !model_id.contains("voxtral")
            }
            OpenAiDiarized | ElevenLabs | GeminiTranscribe => true,
            _ => false,
        };
        let (encodings, max_bytes, max_duration_seconds) = match protocol {
            Chat | GeminiChat => (&[][..], None, None),
            OpenAiAudio | OpenRouterStt => (
                &["wav", "mp3", "ogg", "flac", "mp4", "webm"][..],
                Some(if silicon {
                    50_000_000
                } else {
                    25 * 1024 * 1024
                }),
                None,
            ),
            OpenAiDiarized => (&["mp3"][..], Some(25 * 1024 * 1024), Some(1199)),
            AudioChat => (&["wav", "mp3"][..], None, None),
            GeminiAudio | GeminiInteraction | GeminiTranscribe => (
                &["wav", "mp3", "ogg", "flac", "aac"][..],
                Some(2_000_000_000),
                None,
            ),
            ElevenLabs => (
                &["wav", "mp3", "ogg", "flac", "mp4", "webm"][..],
                Some(128 * 1024 * 1024),
                None,
            ),
        };
        Self {
            model: model.to_owned(),
            protocol,
            source: Source::Preset,
            discovered: false,
            configured: false,
            verified: false,
            temperature: uses_chat_parameters && params.supports_temperature,
            temperature_without_reasoning: uses_chat_parameters
                && params.supports_reasoning
                && params.supports_temperature,
            completion_tokens: uses_chat_parameters
                && params.completion_tokens == "max_completion_tokens",
            reasoning: uses_chat_parameters && params.supports_reasoning,
            language: protocol.is_audio() && !silicon,
            response_format: matches!(protocol, OpenAiAudio | OpenAiDiarized | OpenRouterStt)
                && !silicon,
            text: true,
            timestamps,
            diarization: matches!(protocol, OpenAiDiarized | ElevenLabs | GeminiTranscribe),
            encodings: encodings.iter().map(|s| (*s).to_owned()).collect(),
            max_bytes,
            max_duration_seconds,
            context_window: (!protocol.is_audio())
                .then(|| crate::chat::capabilities::context_window(provider, model))
                .flatten(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_resource_names_keep_the_interactions_protocol() {
        for (model, protocol) in [
            ("models/gemini-3.5-transcribe", Protocol::GeminiTranscribe),
            ("models/gemini-3-flash", Protocol::GeminiInteraction),
        ] {
            let capability = Capability::preset("Google Gemini", model, true);
            assert_eq!(capability.protocol, protocol);
            assert_eq!(capability.model, model);
        }
    }
}
