//! Speech recognition over the network (models/transcription): the legacy Google web recognizer
//! (google_speech.py), OpenAI-compatible transcription APIs (Groq / OpenAI / custom) and Deepgram
//! (transcription_providers.py, transcription_openai_compatible.py, transcription_deepgram.py).
//! They take the audio already encoded (FLAC / 16 kHz WAV, made by vrct-audio as PcmAudio does).
use crate::net::{Body, Http};
use crate::openai;
use anyhow::Result;
use reqwest::blocking::multipart::{Form, Part};
use reqwest::Method;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

/// transcription_lang (native/data/transcription_languages.json): language -> country -> engine -> code
pub struct Languages(Value);

impl Languages {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(Self(serde_json::from_slice(&std::fs::read(path)?)?))
    }

    pub fn new(table: Value) -> Self {
        Self(table)
    }

    /// The whole table (language -> country -> engine -> code), in its order
    pub fn table(&self) -> &Value {
        &self.0
    }

    pub fn code(&self, language: &str, country: &str, engine: &str) -> Option<&str> {
        self.0.get(language)?.get(country)?.get(engine)?.as_str()
    }

    fn entry(&self, language: &str, country: &str) -> Option<&Value> {
        self.0.get(language)?.get(country)
    }
}

/// A failed recognition: Transient may pass by itself (a timeout, a connection failure, a 5xx),
/// so the phrase is skipped; Fatal does not (a wrong key, a rate limit, a failure on this PC)
#[derive(Debug, PartialEq, Eq)]
pub enum AsrError {
    Transient(String),
    Fatal(String),
}

impl From<String> for AsrError {
    fn from(e: String) -> Self {
        AsrError::Fatal(e)
    }
}

/// What `Http::send` gives for a request that did not get its response: timed out, not connected,
/// or cut while it was sent (not one that could not be made: a bad URL or header)
pub fn transient_send(e: &anyhow::Error) -> bool {
    e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_request())
}

/// A response that may be different next time: the server's own failure (5xx)
pub fn transient_status(status: u16) -> bool {
    status >= 500
}

/// A failed API transcription with the ErrorCode the Python provider raises, and whether it is
/// transient (`AsrError`)
#[derive(Debug, PartialEq, Eq)]
pub struct ApiError(pub &'static str, pub bool);

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ApiError {}

pub const AUTH_FAILED: ApiError = ApiError("TRANSCRIPTION_API_AUTH_FAILED", false);
pub const RATE_LIMITED: ApiError = ApiError("TRANSCRIPTION_API_RATE_LIMITED", false);
pub const TIMEOUT: ApiError = ApiError("TRANSCRIPTION_API_TIMEOUT", true);
pub const SERVER_ERROR: ApiError = ApiError("TRANSCRIPTION_API_SERVER_ERROR", false);
/// SERVER_ERROR from a connection failure or a 5xx
pub const SERVER_UNAVAILABLE: ApiError = ApiError("TRANSCRIPTION_API_SERVER_ERROR", true);

/// transcription_providers._HTTP_TIMEOUT (connect 10 s, read 60 s)
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

// ---- Google (legacy web recognizer) ----------------------------------------------------------

/// The key every SpeechRecognition-derived client uses
const GOOGLE_LEGACY_KEY: &str = "AIzaSyBOti4mM-6x9WDnZIjIeyEU21OpBXqWBgw";

/// GoogleSpeechClient.recognize after the FLAC encoding: (joined transcripts, mean confidence).
/// Any transport, HTTP or format failure is an error (GoogleRequestError).
pub fn google_recognize(http: &Http, flac: &[u8], rate: u32, language: &str) -> Result<(String, f64), AsrError> {
    let failed = |transient: bool| {
        let e = "Google recognition request failed".to_string();
        if transient { AsrError::Transient(e) } else { AsrError::Fatal(e) }
    };
    let query = form_urlencode(&[("client", "chromium"), ("lang", language), ("key", GOOGLE_LEGACY_KEY), ("pFilter", "0")]);
    let url = format!("http://www.google.com/speech-api/v2/recognize?{query}");
    let headers = [("content-type", format!("audio/x-flac; rate={rate}"))];
    let response = http
        .send(Method::POST, &url, &headers, Some(Body::Bytes(flac.to_vec())), Some(Duration::from_secs(10)))
        .map_err(|e| failed(transient_send(&e)))?;
    if !response.status().is_success() {
        return Err(failed(transient_status(response.status().as_u16())));
    }
    // reading the body fails only when the connection does (nothing is parsed here)
    let text = response.text().map_err(|_| failed(true))?;
    parse_google_response(&text).map_err(|_| failed(false))
}

/// urllib.parse.urlencode (quote_plus)
fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => (b as char).to_string(),
                b' ' => "+".to_string(),
                b => format!("%{b:02X}"),
            })
            .collect()
    };
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// google_speech.parse_google_response
pub fn parse_google_response(text: &str) -> Result<(String, f64)> {
    let malformed = || anyhow::anyhow!("Malformed Google recognition response");
    let (mut transcripts, mut confidences) = (vec![], vec![]);
    for line in text.lines().filter(|l| !crate::pyfmt::strip(l).is_empty()) {
        let v: Value = serde_json::from_str(line).map_err(|_| malformed())?;
        let results = v.get("result").ok_or_else(malformed)?.as_array().ok_or_else(malformed)?;
        let Some(candidate) = results.first() else { continue };
        let candidate = candidate.as_object().ok_or_else(malformed)?;
        let alternatives = match candidate.get("alternative") {
            None => continue,
            Some(a) => a.as_array().ok_or_else(malformed)?,
        };
        let Some(best) = alternatives.first() else { continue };
        let best = best.as_object().ok_or_else(malformed)?;
        let Some(transcript) = best.get("transcript") else { continue };
        let transcript = transcript.as_str().ok_or_else(malformed)?;
        // type(confidence) in (int, float): JSON booleans are not numbers here
        let confidence = match best.get("confidence") {
            None => 0.5,
            Some(c) => c.as_f64().filter(|_| c.is_number()).ok_or_else(malformed)?,
        };
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(malformed());
        }
        transcripts.push(transcript.to_string());
        confidences.push(confidence);
    }
    if transcripts.is_empty() {
        return Ok((String::new(), 0.0));
    }
    let sum: f64 = confidences.iter().sum();
    Ok((transcripts.join(" "), sum / confidences.len() as f64))
}

// ---- OpenAI-compatible transcription (Groq / OpenAI / custom) ------------------------------

fn map_openai(e: openai::Error) -> ApiError {
    match e {
        openai::Error::Status(401, _) => AUTH_FAILED,
        openai::Error::Status(429, _) => RATE_LIMITED,
        openai::Error::Timeout => TIMEOUT,
        openai::Error::Connection(_) => SERVER_UNAVAILABLE,
        openai::Error::Status(status, _) if transient_status(status) => SERVER_UNAVAILABLE,
        _ => SERVER_ERROR,
    }
}

/// OpenAICompatibleTranscriptionProvider
pub struct WhisperApi {
    pub http: Http,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    /// "Groq_Whisper" / "OpenAI_Whisper" / "Custom_Whisper": the column of transcription_lang
    pub engine_name: String,
    /// speech.cpp's server: it refuses `temperature` and any model name but its own, so that is
    /// not sent, nor an empty `model` (it answers {"text", "segments"} as verbose_json)
    pub minimal_request: bool,
    /// speech.cpp model that takes a `language` (catalog's takes_language): always sent, as the Whisper column's code
    pub takes_language: bool,
}

impl WhisperApi {
    /// transcribe(audio, language, country, avg_logprob, no_speech_prob, force_language):
    /// (text, confidence, is_definitive). `wav` is the 16 kHz / 16 bit WAV.
    // the parameters of the Python method
    #[allow(clippy::too_many_arguments)]
    pub fn transcribe(&self, languages: &Languages, wav: &[u8], language: &str, country: &str, avg_logprob: f64,
                      no_speech_prob: f64, force_language: bool) -> Result<(String, f64, bool), ApiError> {
        self.transcribe_with_hints(languages, wav, language, country, avg_logprob, no_speech_prob, force_language, &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn transcribe_with_hints(&self, languages: &Languages, wav: &[u8], language: &str, country: &str, avg_logprob: f64,
                                 no_speech_prob: f64, force_language: bool, hint_words: &[&str]) -> Result<(String, f64, bool), ApiError> {
        // ponytail: Python raises KeyError here (outside its try) for a language missing from the
        // table; VRCT only offers languages that are in it
        let force_language = force_language || self.takes_language;
        let column = if self.takes_language { "Whisper" } else { &self.engine_name };
        let source_language = if force_language {
            Some(languages.code(language, country, column).ok_or(SERVER_ERROR)?.to_string())
        } else {
            None
        };
        let base = if self.base_url.is_empty() { openai::DEFAULT_BASE_URL } else { &self.base_url };
        let headers = [("accept", "application/json".to_string()), ("authorization", format!("Bearer {}", self.api_key))];
        let prompt = (self.minimal_request && self.model.starts_with("Qwen3-ASR-"))
            .then(|| hint_words.iter().map(|word| word.trim()).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(", "))
            .filter(|text| !text.is_empty());
        let form = || {
            let mut form = Form::new();
            if !(self.minimal_request && self.model.is_empty()) {
                form = form.text("model", self.model.clone());
            }
            if let Some(l) = &source_language {
                form = form.text("language", l.clone());
            }
            if let Some(text) = &prompt {
                form = form.text("prompt", text.clone());
            }
            let file = Part::bytes(wav.to_vec()).file_name("audio.wav").mime_str("audio/wav").unwrap();
            form = form.text("response_format", "verbose_json");
            if !self.minimal_request {
                form = form.text("temperature", "0.0");
            }
            Some(Body::Multipart(form.part("file", file)))
        };
        let response = openai::send(&self.http, Method::POST, &openai::url(base, "audio/transcriptions"), &headers, &form,
                                    HTTP_TIMEOUT)
            .map_err(map_openai)?;
        let segments = response.get("segments").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut accepted: Vec<f64> = vec![];
        let mut text = String::new();
        if !segments.is_empty() {
            for s in &segments {
                let avg = s.get("avg_logprob").and_then(Value::as_f64).unwrap_or(0.0);
                let nsp = s.get("no_speech_prob").and_then(Value::as_f64).unwrap_or(0.0);
                if avg < avg_logprob || nsp > no_speech_prob {
                    continue;
                }
                text += s.get("text").and_then(Value::as_str).unwrap_or("");
                accepted.push(avg);
            }
        } else {
            text = response.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        }
        if text.is_empty() {
            return Ok((String::new(), 0.0, false));
        }
        let confidence = if accepted.is_empty() {
            0.5
        } else {
            (accepted.iter().sum::<f64>() / accepted.len() as f64).exp()
        };
        let detected = response.get("language").and_then(Value::as_str);
        let is_definitive = force_language
            || detected.is_some_and(|d| languages.code(language, country, column) == Some(d));
        Ok((text, confidence, is_definitive))
    }
}

/// checkTranscriptionApiKey: the model list can be fetched
pub fn check_whisper_api_key(http: &Http, api_key: &str, base_url: &str) -> bool {
    let base = if base_url.is_empty() { openai::DEFAULT_BASE_URL } else { base_url };
    openai::list_models(http, base, api_key, openai::DEFAULT_TIMEOUT).is_ok()
}

/// getAvailableTranscriptionModels(api_key, base_url, keyword_filter)
pub fn whisper_api_models(http: &Http, api_key: &str, base_url: &str, keywords: Option<&[&str]>) -> Result<Vec<String>> {
    let base = if base_url.is_empty() { openai::DEFAULT_BASE_URL } else { base_url };
    let models = openai::list_models(http, base, api_key, openai::DEFAULT_TIMEOUT)?;
    let mut ids: Vec<String> = models.iter().map(|m| m.get("id").and_then(Value::as_str).unwrap_or("").to_string()).collect();
    if let Some(keywords) = keywords.filter(|k| !k.is_empty()) {
        ids.retain(|m| keywords.iter().any(|kw| m.to_lowercase().contains(kw)));
    }
    ids.sort();
    Ok(ids)
}

/// transcription_openai_compatible.TRANSCRIPTION_MODEL_KEYWORDS
pub const TRANSCRIPTION_MODEL_KEYWORDS: [&str; 2] = ["whisper", "transcribe"];

// ---- Deepgram -----------------------------------------------------------------------------

const DEEPGRAM_BASE_URL: &str = "https://api.deepgram.com/v1";
const DEEPGRAM_MAX_KEYTERMS: usize = 100;
const DEEPGRAM_MAX_KEYTERM_TOKENS: usize = 500;

fn estimate_keyterm_tokens(term: &str) -> usize {
    let mut tokens = 1;
    let mut ascii_run = 0usize;
    for ch in term.chars() {
        if ch.is_ascii_alphanumeric() {
            ascii_run += 1;
        } else {
            if ascii_run > 0 {
                tokens += ascii_run.div_ceil(3);
                ascii_run = 0;
            }
            if !ch.is_whitespace() {
                tokens += ch.len_utf8();
            }
        }
    }
    if ascii_run > 0 {
        tokens += ascii_run.div_ceil(3);
    }
    tokens
}

fn deepgram_keyterms<'a>(model: &str, hint_words: &[&'a str]) -> Vec<&'a str> {
    if !model.to_ascii_lowercase().starts_with("nova-3") {
        return vec![];
    }
    let mut terms = vec![];
    let mut tokens = 0usize;
    for word in hint_words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        if terms.contains(&word) {
            continue;
        }
        let cost = estimate_keyterm_tokens(word);
        if tokens + cost > DEEPGRAM_MAX_KEYTERM_TOKENS {
            continue;
        }
        tokens += cost;
        terms.push(word);
        if terms.len() == DEEPGRAM_MAX_KEYTERMS {
            break;
        }
    }
    terms
}

/// DeepgramProvider
pub struct Deepgram {
    pub http: Http,
    pub api_key: String,
    pub model: String,
    pub model_languages: Vec<String>,
}

impl Deepgram {
    /// transcribe(...): (text, confidence, True); the language is given when it resolves for the
    /// model (force_language), otherwise detected.
    pub fn transcribe(&self, languages: &Languages, wav: &[u8], language: &str, country: &str,
                      force_language: bool, hint_words: &[&str]) -> Result<(String, f64, bool), ApiError> {
        let resolved = if force_language { resolve_deepgram_language(languages, language, country, &self.model_languages) } else { None };
        let mut params = vec![("model", self.model.as_str())];
        match &resolved {
            Some(code) => params.push(("language", code)),
            None => params.push(("detect_language", "true")),
        }
        let keyterms = deepgram_keyterms(&self.model, hint_words);
        for term in &keyterms {
            params.push(("keyterm", term));
        }
        if !keyterms.is_empty() {
            params.push(("redact_usage", "true"));
        }
        let url = format!("{DEEPGRAM_BASE_URL}/listen?{}", form_urlencode(&params));
        let headers = [("authorization", format!("Token {}", self.api_key)), ("content-type", "audio/wav".to_string())];
        let response = match self.http.send(Method::POST, &url, &headers, Some(Body::Bytes(wav.to_vec())), Some(HTTP_TIMEOUT)) {
            Ok(r) => r,
            Err(e) if e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_timeout()) => return Err(TIMEOUT),
            Err(e) if transient_send(&e) => return Err(SERVER_UNAVAILABLE),
            Err(_) => return Err(SERVER_ERROR),
        };
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(AUTH_FAILED),
            429 => return Err(RATE_LIMITED),
            status if transient_status(status) => return Err(SERVER_UNAVAILABLE),
            _ => return Err(SERVER_ERROR),
        }
        // response.json() in two steps: a body that could not be read is the connection's failure
        let body = response.bytes().map_err(|_| SERVER_UNAVAILABLE)?;
        let payload: Value = serde_json::from_slice(&body).map_err(|_| SERVER_ERROR)?;
        let Some(alternative) = payload.pointer("/results/channels/0/alternatives/0") else {
            return Ok((String::new(), 0.0, false));
        };
        let text = alternative.get("transcript").and_then(Value::as_str).unwrap_or("").to_string();
        if text.is_empty() {
            return Ok((String::new(), 0.0, false));
        }
        let confidence = alternative.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);
        Ok((text, confidence, true))
    }
}

/// checkDeepgramApiKey
pub fn check_deepgram_key(http: &Http, api_key: &str) -> bool {
    let headers = [("authorization", format!("Token {api_key}"))];
    http.get(&format!("{DEEPGRAM_BASE_URL}/models"), &headers, Some(HTTP_TIMEOUT)).is_ok_and(|r| r.status().as_u16() == 200)
}

/// getAvailableDeepgramModelsDetailed: the batch-capable STT models (canonical_name, merged languages), by name
pub fn deepgram_models(http: &Http, api_key: &str) -> Vec<(String, Vec<String>)> {
    let headers = [("authorization", format!("Token {api_key}"))];
    let Ok(response) = http.get(&format!("{DEEPGRAM_BASE_URL}/models"), &headers, Some(HTTP_TIMEOUT)) else { return vec![] };
    if !response.status().is_success() {
        return vec![];
    }
    let Ok(body) = response.json::<Value>() else { return vec![] };
    let mut by_name: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for m in body.get("stt").and_then(Value::as_array).into_iter().flatten() {
        if m.get("batch") != Some(&json!(true)) {
            continue;
        }
        let name = m.get("canonical_name").and_then(Value::as_str).filter(|s| !s.is_empty())
            .or_else(|| m.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let langs = by_name.entry(name.to_string()).or_default();
        for code in m.get("languages").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !code.is_empty() && !langs.iter().any(|existing| existing == code) {
                langs.push(code.to_string());
            }
        }
    }
    by_name.into_iter().collect()
}

pub fn preferred_deepgram_model(models: &[String]) -> Option<&String> {
    models.iter().find(|m| *m == "nova-3-general").or_else(|| models.first())
}

/// resolveDeepgramLanguageCode: the model's own code for the language (Google's regional code
/// exactly, else Whisper's base code), None when nothing matches or the model is "multi".
pub fn resolve_deepgram_language(languages: &Languages, language: &str, country: &str, model_languages: &[String]) -> Option<String> {
    let entry = languages.entry(language, country)?;
    // {lowercase: first original}, in order
    let mut normalized: Vec<(String, String)> = vec![];
    for code in model_languages.iter().filter(|c| !c.is_empty()) {
        if !normalized.iter().any(|(n, _)| *n == code.to_lowercase()) {
            normalized.push((code.to_lowercase(), code.clone()));
        }
    }
    if normalized.is_empty() || normalized.iter().any(|(n, _)| n == "multi") {
        return None;
    }
    if let Some(google) = entry.get("Google").and_then(Value::as_str).filter(|g| !g.is_empty()) {
        if let Some((_, original)) = normalized.iter().find(|(n, _)| *n == google.to_lowercase()) {
            return Some(original.clone());
        }
    }
    let whisper = entry.get("Whisper").and_then(Value::as_str).filter(|w| !w.is_empty())?;
    let base = |c: &str| c.split('-').next().unwrap_or("").to_lowercase();
    let wanted = base(whisper);
    normalized.iter().find(|(n, _)| base(n) == wanted).map(|(_, original)| original.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_errors_are_classified() {
        let status = |s| map_openai(openai::Error::Status(s, String::new()));
        assert_eq!(map_openai(openai::Error::Timeout), TIMEOUT);
        assert_eq!(map_openai(openai::Error::Connection(String::new())), SERVER_UNAVAILABLE);
        for s in [500, 502, 503, 504] {
            assert_eq!(status(s), SERVER_UNAVAILABLE, "{s}");
        }
        for s in [401, 403, 408, 409, 429] {
            assert!(!status(s).1, "{s}");
        }
        assert_eq!(map_openai(openai::Error::Other(String::new())), SERVER_ERROR);
    }

    /// speech.cpp's request: a model that takes a language carries the Whisper column's code of it even
    /// though the caller does not force one; Haas-ja's carries none (it refuses the field)
    #[test]
    fn a_speech_cpp_request_carries_a_language_only_for_models_that_take_one() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", server.server_addr().to_ip().unwrap());
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen = bodies.clone();
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                std::io::Read::read_to_string(request.as_reader(), &mut body).unwrap();
                seen.lock().unwrap().push(body);
                let _ = request.respond(tiny_http::Response::from_string(r#"{"text": "hi"}"#));
            }
        });
        let languages = Languages::new(json!({"English": {"United States": {"Whisper": "en", "Google": "en-US"}}}));
        let api = |takes_language| WhisperApi { http: Http::local().unwrap(), api_key: String::new(), base_url: base_url.clone(),
                                                model: "M".into(), engine_name: "speech.cpp:m".into(), minimal_request: true, takes_language };
        let (text, _, definitive) = api(true).transcribe(&languages, b"wav", "English", "United States", -1.0, 0.6, false).unwrap();
        assert_eq!((text.as_str(), definitive), ("hi", true));
        api(false).transcribe(&languages, b"wav", "English", "United States", -1.0, 0.6, false).unwrap();
        for id in ["qwen3-asr-1.7b", "qwen3-asr-0.6b", "cohere-transcribe-2.0", "cohere-transcribe-2.0-q4k", "cohere-transcribe-2.0-nano"] {
            let mut local = api(true);
            local.model = crate::weights::speech_model(id).unwrap().speech_name.clone().unwrap();
            let send = |client: &WhisperApi, hints: &[&str]| {
                client.transcribe_with_hints(&languages, b"wav", "English", "United States", -1.0, 0.6, false, hints).unwrap();
                bodies.lock().unwrap().last().unwrap().clone()
            };
            let hints = [" 브챗 ", "", "트래커"];
            let body = send(&local, &hints);
            assert_eq!(body.contains("name=\"prompt\""), id.starts_with("qwen3-"), "{id}");
            assert_eq!(body.contains("브챗, 트래커"), id.starts_with("qwen3-"), "{id}");
            assert!(!send(&local, &[" "]).contains("name=\"prompt\""));
            local.minimal_request = false;
            assert!(!send(&local, &hints).contains("name=\"prompt\""));
        }
        let bodies = bodies.lock().unwrap();
        let field = |b: &str| b.split("name=\"language\"").nth(1).is_some_and(|rest| rest.trim_start().lines().next() == Some("en"));
        assert!(field(&bodies[0]) && bodies[0].contains("name=\"model\"") && !bodies[0].contains("temperature"), "{}", bodies[0]);
        assert!(!bodies[1].contains("name=\"language\"") && bodies[1].contains("name=\"model\""), "{}", bodies[1]);
    }

    /// A request that cannot be made is not transient: a custom URL that is no URL, a key that
    /// cannot be a header
    #[test]
    fn a_request_that_cannot_be_made_is_fatal() {
        let languages = Languages::new(json!({}));
        let api = |base_url: &str, api_key: &str| WhisperApi {
            http: Http::new().unwrap(),
            api_key: api_key.into(),
            base_url: base_url.into(),
            model: "whisper-1".into(),
            engine_name: "Custom_Whisper".into(),
            minimal_request: false,
            takes_language: false,
        };
        for api in [api("not a url", "key"), api("http://127.0.0.1:9/v1", "bad\nkey")] {
            assert_eq!(api.transcribe(&languages, b"", "Japanese", "Japan", -0.8, 0.6, false), Err(SERVER_ERROR), "{}", api.base_url);
        }
    }

    #[test]
    fn deepgram_sends_keyterms_only_for_nova3_up_to_limit() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let urls = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen = urls.clone();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                seen.lock().unwrap().push(request.url().to_string());
                let _ = request.respond(tiny_http::Response::from_string(
                    r#"{"results":{"channels":[{"alternatives":[{"transcript":"도휘님","confidence":0.99}]}]}}"#,
                ));
            }
        });
        let http = Http::redirected(&format!("http://{addr}")).unwrap();
        let languages = Languages::new(json!({"Korean": {"South Korea": {"Whisper": "ko", "Google": "ko-KR"}}}));
        let nova3 = Deepgram { http: http.clone(), api_key: "k".into(), model: "nova-3".into(), model_languages: vec!["ko".into()] };
        let (text, _, _) = nova3.transcribe(&languages, b"wav", "Korean", "South Korea", true, &["도휘님", " 눈님 ", "", "도휘님", "치짱님"]).unwrap();
        assert_eq!(text, "도휘님");

        let nova2 = Deepgram { http: http.clone(), api_key: "k".into(), model: "nova-2".into(), model_languages: vec!["ko".into()] };
        nova2.transcribe(&languages, b"wav", "Korean", "South Korea", true, &["도휘님"]).unwrap();

        let many: Vec<String> = (0..120).map(|i| format!("nick{i}")).collect();
        let many_refs: Vec<&str> = many.iter().map(String::as_str).collect();
        nova3.transcribe(&languages, b"wav", "Korean", "South Korea", true, &many_refs).unwrap();

        let long_ko: Vec<String> = (0..80).map(|i| format!("가나다라마바사{i}")).collect();
        let long_refs: Vec<&str> = long_ko.iter().map(String::as_str).collect();
        nova3.transcribe(&languages, b"wav", "Korean", "South Korea", true, &long_refs).unwrap();

        let oversized = "도".repeat(200);
        nova3.transcribe(&languages, b"wav", "Korean", "South Korea", true, &[oversized.as_str(), "도휘님"]).unwrap();
        nova3.transcribe(&languages, b"wav", "Korean", "South Korea", true, &[]).unwrap();

        let urls = urls.lock().unwrap();
        assert!(urls[0].contains("model=nova-3&language=ko&keyterm=%EB%8F%84%ED%9C%98%EB%8B%98&keyterm=%EB%88%88%EB%8B%98&keyterm=%EC%B9%98%EC%A7%B1%EB%8B%98&redact_usage=true"), "{}", urls[0]);
        assert!(!urls[1].contains("keyterm=") && !urls[1].contains("redact_usage="), "{}", urls[1]);
        assert_eq!(urls[2].matches("&keyterm=").count(), DEEPGRAM_MAX_KEYTERMS, "{}", urls[2]);
        assert!(urls[2].ends_with("&redact_usage=true"), "{}", urls[2]);
        let long_count = urls[3].matches("&keyterm=").count();
        assert!(long_count > 0 && long_count < 80, "expected token cap below 80, got {long_count}: {}", urls[3]);
        assert!(urls[4].contains("&keyterm=%EB%8F%84%ED%9C%98%EB%8B%98&redact_usage=true"), "{}", urls[4]);
        assert_eq!(urls[4].matches("&keyterm=").count(), 1, "{}", urls[4]);
        assert!(!urls[5].contains("keyterm=") && !urls[5].contains("redact_usage="), "{}", urls[5]);
    }

    #[test]
    fn deepgram_models_uses_canonical_name_and_merges_languages() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                let _ = request.respond(tiny_http::Response::from_string(r#"{"stt":[
                    {"name":"general","canonical_name":"nova-3-general","batch":true,"languages":["en","en-US"]},
                    {"name":"general","canonical_name":"nova-3-general","batch":true,"languages":["ko","ko-KR"]},
                    {"name":"general","canonical_name":"nova-3-general","batch":false,"languages":["fr"]},
                    {"name":"2-atc","canonical_name":"nova-2-atc","batch":true,"languages":["en"]},
                    {"name":"legacy-only","batch":true,"languages":["ja"]}
                ]}"#));
            }
        });
        let http = Http::redirected(&format!("http://{addr}")).unwrap();
        let models = deepgram_models(&http, "k");
        assert_eq!(models, vec![
            ("legacy-only".into(), vec!["ja".into()]),
            ("nova-2-atc".into(), vec!["en".into()]),
            ("nova-3-general".into(), vec!["en".into(), "en-US".into(), "ko".into(), "ko-KR".into()]),
        ]);
        let names: Vec<String> = models.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(preferred_deepgram_model(&names).map(String::as_str), Some("nova-3-general"));
    }
}
