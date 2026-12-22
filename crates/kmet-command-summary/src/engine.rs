//! ONNX Runtime and tokenizer engine. Compiled only with the `inference` feature.

use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use half::f16;
use ort::ep::CPU;
use ort::session::Session;
use ort::value::{DynValue, Outlet, Tensor, TensorElementType, ValueType};
use tokenizers::models::bpe::BPE;
use tokenizers::pre_tokenizers::byte_level::ByteLevel;
use tokenizers::processors::roberta::RobertaProcessing;
use tokenizers::tokenizer::{AddedToken, Tokenizer};

use crate::config::{
    DECODER_MODEL_FILE, ENCODER_MODEL_FILE, SummaryConfig, is_encoder_decoder_dir,
};
use crate::error::SummaryError;
use crate::prompt::PromptTemplate;
use crate::service::{Engine, InferenceRequest};

/// Local engine that owns ONNX sessions and one tokenizer.
pub struct OnnxEngine {
    model: Model,
    tokenizer: Tokenizer,
    prompt_template: PromptTemplate,
}

enum Model {
    Decoder {
        session: Mutex<Session>,
        eos_ids: Vec<u32>,
        layout: GraphLayout,
    },
    EncoderDecoder {
        encoder: Mutex<Session>,
        decoder: Mutex<Session>,
        eos_ids: Vec<u32>,
        decoder_start_id: u32,
        layout: EncoderDecoderLayout,
    },
}

struct EncoderDecoderLayout {
    decoder_input: String,
    decoder_mask: Option<String>,
    encoder_hidden: String,
    encoder_mask: Option<String>,
    logits_output: String,
}

struct GraphLayout {
    has_attention_mask: bool,
    has_position_ids: bool,
    cache_inputs: Vec<CacheIO>,
    logits_output: String,
    initial_cache: Vec<FloatTensor>,
}

struct CacheIO {
    input: String,
    output: String,
}

type Dims = Vec<i64>;

#[derive(Debug, Clone)]
enum FloatTensor {
    F32 { shape: Dims, data: Vec<f32> },
    F16 { shape: Dims, data: Vec<f16> },
}

impl FloatTensor {
    fn zeros(shape: Dims, element: TensorElementType) -> Result<Self, SummaryError> {
        match element {
            TensorElementType::Float32 => Ok(Self::F32 {
                shape,
                data: Vec::new(),
            }),
            TensorElementType::Float16 => Ok(Self::F16 {
                shape,
                data: Vec::new(),
            }),
            other => Err(SummaryError::Unavailable(format!(
                "unsupported cache tensor type {other:?}"
            ))),
        }
    }

    fn extract(value: &DynValue) -> Result<Self, SummaryError> {
        let Some(element) = value.dtype().tensor_type() else {
            return Err(SummaryError::Unavailable(
                "model output is not a tensor".to_owned(),
            ));
        };
        match element {
            TensorElementType::Float32 => {
                let (shape, data) = value.try_extract_tensor::<f32>().map_err(|error| {
                    SummaryError::Inference(format!("tensor extract failed: {error}"))
                })?;
                Ok(Self::F32 {
                    shape: shape.iter().copied().collect(),
                    data: data.to_vec(),
                })
            }
            TensorElementType::Float16 => {
                let (shape, data) = value.try_extract_tensor::<f16>().map_err(|error| {
                    SummaryError::Inference(format!("tensor extract failed: {error}"))
                })?;
                Ok(Self::F16 {
                    shape: shape.iter().copied().collect(),
                    data: data.to_vec(),
                })
            }
            other => Err(SummaryError::Unavailable(format!(
                "unsupported model tensor type {other:?}"
            ))),
        }
    }

    fn into_value(self) -> Result<DynValue, SummaryError> {
        match self {
            Self::F32 { shape, data } => Tensor::from_array((shape, data))
                .map(Tensor::into_dyn)
                .map_err(ort_error),
            Self::F16 { shape, data } => Tensor::from_array((shape, data))
                .map(Tensor::into_dyn)
                .map_err(ort_error),
        }
    }

    fn argmax_last_row(&self) -> Result<u32, SummaryError> {
        match self {
            Self::F32 { shape, data } => {
                let start = last_row_start(shape, data.len())?;
                argmax_f32(data.get(start..).unwrap_or_default())
            }
            Self::F16 { shape, data } => {
                let start = last_row_start(shape, data.len())?;
                let mut best = 0usize;
                let mut best_value = f16::NEG_INFINITY;
                for (index, value) in data.get(start..).unwrap_or_default().iter().enumerate() {
                    if *value > best_value {
                        best_value = *value;
                        best = index;
                    }
                }
                u32::try_from(best)
                    .map_err(|_| SummaryError::Inference("token id out of range".to_owned()))
            }
        }
    }
}

impl OnnxEngine {
    /// Load the model and tokenizer from the configured local directory.
    pub fn load(config: &SummaryConfig) -> Result<Self, SummaryError> {
        if let Some(path) = config.onnxruntime_lib.as_deref() {
            let _ = ort::init_from(path)
                .map_err(|error| {
                    SummaryError::Unavailable(format!(
                        "failed to load ONNX Runtime library {}: {error}",
                        path.display()
                    ))
                })?
                .commit();
        }
        let dir = config.require_model_dir()?;
        let threads = config.effective_worker_threads();
        let encoder_decoder = is_encoder_decoder_dir(dir);
        let tokenizer = load_tokenizer(dir, encoder_decoder)?;
        let mut eos_ids = Vec::new();
        for token in ["<|im_end|>", "<|endoftext|>", "</s>"] {
            if let Some(id) = tokenizer.token_to_id(token)
                && !eos_ids.contains(&id)
            {
                eos_ids.push(id);
            }
        }
        let model = if encoder_decoder {
            let encoder = build_session(&dir.join(ENCODER_MODEL_FILE), threads)?;
            let decoder = build_session(&dir.join(DECODER_MODEL_FILE), threads)?;
            let layout = EncoderDecoderLayout::inspect(&decoder)?;
            let meta = load_model_meta(dir);
            for id in &meta.eos_ids {
                if !eos_ids.contains(id) {
                    eos_ids.push(*id);
                }
            }
            let decoder_start_id = meta.decoder_start_id.unwrap_or(0);
            Model::EncoderDecoder {
                encoder: Mutex::new(encoder),
                decoder: Mutex::new(decoder),
                eos_ids,
                decoder_start_id,
                layout,
            }
        } else {
            let session = build_session(&dir.join(&config.model_file), threads)?;
            let model_shape = load_model_shape(dir);
            let layout = GraphLayout::inspect(&session, &model_shape)?;
            Model::Decoder {
                session: Mutex::new(session),
                eos_ids,
                layout,
            }
        };
        Ok(Self {
            model,
            tokenizer,
            prompt_template: config.prompt_template,
        })
    }

    fn encode(&self, text: &str, add_special_tokens: bool) -> Result<Vec<i64>, SummaryError> {
        let encoding = self
            .tokenizer
            .encode(text, add_special_tokens)
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        Ok(encoding.get_ids().iter().map(|id| i64::from(*id)).collect())
    }

    fn encode_prompt(&self, request: &InferenceRequest) -> Result<Vec<i64>, SummaryError> {
        let max_input = request.limits.max_input_tokens.max(1);
        let (prefix, command, suffix) = self.prompt_template.parts(&request.command);
        let full = format!("{prefix}{command}{suffix}");
        let prompt_ids = self.encode(&full, true)?;
        if prompt_ids.len() <= max_input {
            return Ok(prompt_ids);
        }
        // Keep the template prefix and suffix and fit the command by shortening
        // it at character boundaries.
        let chars: Vec<char> = command.chars().collect();
        let mut low = 0usize;
        let mut high = chars.len();
        let mut best: Vec<i64> = Vec::new();
        while low <= high {
            let mid = low + (high - low) / 2;
            let shortened: String = chars.iter().take(mid).collect();
            let candidate = format!("{prefix}{shortened}{suffix}");
            let ids = self.encode(&candidate, true)?;
            if !ids.is_empty() && ids.len() <= max_input {
                best = ids;
                low = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                high = mid - 1;
            }
        }
        if best.is_empty() {
            let empty = format!("{prefix}{suffix}");
            best = self.encode(&empty, true)?;
        }
        best.truncate(max_input);
        Ok(best)
    }

    #[allow(clippy::too_many_lines)]
    fn generate(&self, request: &InferenceRequest) -> Result<String, SummaryError> {
        let deadline = Instant::now() + request.limits.timeout;
        let prompt_ids = self.encode_prompt(request)?;
        if prompt_ids.is_empty() {
            return Err(SummaryError::Inference("empty prompt".to_owned()));
        }
        let max_new = request.limits.max_new_tokens;
        let generated = match &self.model {
            Model::Decoder {
                session,
                eos_ids,
                layout,
            } => Self::generate_decoder(&prompt_ids, max_new, deadline, session, eos_ids, layout)?,
            Model::EncoderDecoder {
                encoder,
                decoder,
                eos_ids,
                decoder_start_id,
                layout,
            } => Self::generate_encoder_decoder(
                &prompt_ids,
                max_new,
                deadline,
                encoder,
                decoder,
                eos_ids,
                *decoder_start_id,
                layout,
            )?,
        };
        if generated.is_empty() {
            return Ok(String::new());
        }
        let decoded = self
            .tokenizer
            .decode(&generated, true)
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        if std::env::var_os("KMET_COMMAND_SUMMARY_DEBUG").is_some() {
            eprintln!(
                "summary debug: input_tokens={} generated_ids={generated:?} raw={decoded:?}",
                prompt_ids.len()
            );
        }
        Ok(decoded)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn generate_decoder(
        prompt_ids: &[i64],
        max_new: usize,
        deadline: Instant,
        session: &Mutex<Session>,
        eos_ids: &[u32],
        layout: &GraphLayout,
    ) -> Result<Vec<u32>, SummaryError> {
        let mut prompt_ids = prompt_ids.to_vec();
        let mut generated: Vec<u32> = Vec::new();
        let mut cache: Vec<FloatTensor> = layout.initial_cache.clone();
        let mut session = session
            .lock()
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        for _step in 0..max_new {
            if Instant::now() >= deadline {
                return Err(SummaryError::Timeout);
            }
            let (step_ids, past_len) = if layout.cache_inputs.is_empty() {
                (prompt_ids.clone(), 0usize)
            } else if let Some(last) = generated.last() {
                (
                    vec![i64::from(*last)],
                    prompt_ids.len() + generated.len() - 1,
                )
            } else {
                (prompt_ids.clone(), 0)
            };
            let step_len = step_ids.len();
            let total_len = past_len + step_len;
            let mut inputs: Vec<(String, DynValue)> = Vec::new();
            inputs.push((
                "input_ids".to_owned(),
                tensor_i64(
                    vec![1, i64::try_from(step_len).map_err(infer_error)?],
                    step_ids,
                )?,
            ));
            if layout.has_attention_mask {
                let mask = vec![1_i64; total_len];
                inputs.push((
                    "attention_mask".to_owned(),
                    tensor_i64(
                        vec![1, i64::try_from(total_len).map_err(infer_error)?],
                        mask,
                    )?,
                ));
            }
            if layout.has_position_ids {
                let positions: Vec<i64> = (past_len..total_len)
                    .map(|index| i64::try_from(index).map_err(infer_error))
                    .collect::<Result<_, _>>()?;
                inputs.push((
                    "position_ids".to_owned(),
                    tensor_i64(
                        vec![1, i64::try_from(step_len).map_err(infer_error)?],
                        positions,
                    )?,
                ));
            }
            for (index, cache_input) in layout.cache_inputs.iter().enumerate() {
                let value = cache.get(index).cloned().ok_or_else(|| {
                    SummaryError::Inference("missing initial cache tensor".to_owned())
                })?;
                inputs.push((cache_input.input.clone(), value.into_value()?));
            }
            let outputs = session
                .run(inputs)
                .map_err(|error| SummaryError::Inference(error.to_string()))?;
            let next_token = {
                let logits = outputs.get(&layout.logits_output).ok_or_else(|| {
                    SummaryError::Inference(format!(
                        "missing logits output {}",
                        layout.logits_output
                    ))
                })?;
                FloatTensor::extract(logits)?.argmax_last_row()?
            };
            if eos_ids.contains(&next_token) {
                break;
            }
            generated.push(next_token);
            if layout.cache_inputs.is_empty() {
                prompt_ids.push(i64::from(next_token));
            } else if generated.len() < max_new {
                for (index, cache_input) in layout.cache_inputs.iter().enumerate() {
                    let Some(value) = outputs.get(&cache_input.output) else {
                        return Err(SummaryError::Inference(format!(
                            "missing cache output {}",
                            cache_input.output
                        )));
                    };
                    cache[index] = FloatTensor::extract(value)?;
                }
            }
        }
        Ok(generated)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn generate_encoder_decoder(
        prompt_ids: &[i64],
        max_new: usize,
        deadline: Instant,
        encoder: &Mutex<Session>,
        decoder: &Mutex<Session>,
        eos_ids: &[u32],
        decoder_start_id: u32,
        layout: &EncoderDecoderLayout,
    ) -> Result<Vec<u32>, SummaryError> {
        let seq_len = i64::try_from(prompt_ids.len()).map_err(infer_error)?;
        let encoder_mask = vec![1_i64; prompt_ids.len()];
        let encoder_inputs = vec![
            (
                "input_ids".to_owned(),
                tensor_i64(vec![1, seq_len], prompt_ids.to_vec())?,
            ),
            (
                "attention_mask".to_owned(),
                tensor_i64(vec![1, seq_len], encoder_mask.clone())?,
            ),
        ];
        let hidden = {
            let mut encoder = encoder
                .lock()
                .map_err(|error| SummaryError::Inference(error.to_string()))?;
            let outputs = encoder
                .run(encoder_inputs)
                .map_err(|error| SummaryError::Inference(error.to_string()))?;
            let hidden = outputs.get("last_hidden_state").ok_or_else(|| {
                SummaryError::Inference("missing encoder output last_hidden_state".to_owned())
            })?;
            FloatTensor::extract(hidden)?
        };
        let mut generated: Vec<u32> = Vec::new();
        let mut decoder_ids: Vec<i64> = vec![i64::from(decoder_start_id)];
        let mut decoder = decoder
            .lock()
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        for _step in 0..max_new {
            if Instant::now() >= deadline {
                return Err(SummaryError::Timeout);
            }
            let decoder_len = i64::try_from(decoder_ids.len()).map_err(infer_error)?;
            let mut inputs: Vec<(String, DynValue)> = vec![
                (
                    layout.decoder_input.clone(),
                    tensor_i64(vec![1, decoder_len], decoder_ids.clone())?,
                ),
                (layout.encoder_hidden.clone(), hidden.clone().into_value()?),
            ];
            if let Some(name) = &layout.decoder_mask {
                inputs.push((
                    name.clone(),
                    tensor_i64(vec![1, decoder_len], vec![1_i64; decoder_ids.len()])?,
                ));
            }
            if let Some(name) = &layout.encoder_mask {
                inputs.push((
                    name.clone(),
                    tensor_i64(vec![1, seq_len], encoder_mask.clone())?,
                ));
            }
            let outputs = decoder
                .run(inputs)
                .map_err(|error| SummaryError::Inference(error.to_string()))?;
            let logits = outputs.get(&layout.logits_output).ok_or_else(|| {
                SummaryError::Inference(format!(
                    "missing decoder logits output {}",
                    layout.logits_output
                ))
            })?;
            let next_token = FloatTensor::extract(logits)?.argmax_last_row()?;
            if eos_ids.contains(&next_token) {
                break;
            }
            generated.push(next_token);
            decoder_ids.push(i64::from(next_token));
        }
        Ok(generated)
    }
}

impl Engine for OnnxEngine {
    fn infer(&self, request: &InferenceRequest) -> Result<String, SummaryError> {
        self.generate(request)
    }
}

#[derive(Debug, Default)]
struct ModelShape {
    kv_heads: Option<i64>,
    head_dim: Option<i64>,
}

fn load_model_shape(dir: &Path) -> ModelShape {
    let Ok(text) = std::fs::read_to_string(dir.join("config.json")) else {
        return ModelShape::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return ModelShape::default();
    };
    let hidden = value.get("hidden_size").and_then(serde_json::Value::as_i64);
    let heads = value
        .get("num_attention_heads")
        .and_then(serde_json::Value::as_i64);
    let kv_heads = value
        .get("num_key_value_heads")
        .and_then(serde_json::Value::as_i64)
        .or(heads);
    let head_dim = value
        .get("head_dim")
        .and_then(serde_json::Value::as_i64)
        .filter(|dim| *dim > 0)
        .or_else(|| {
            hidden
                .zip(heads)
                .and_then(|(hidden, heads)| (heads > 0).then(|| hidden / heads))
        });
    ModelShape { kv_heads, head_dim }
}

fn load_tokenizer(dir: &Path, encoder_decoder: bool) -> Result<Tokenizer, SummaryError> {
    let path = dir.join("tokenizer.json");
    let vocab = dir.join("vocab.json");
    let merges = dir.join("merges.txt");
    let has_roberta_files = vocab.is_file() && merges.is_file();
    // Encoder-decoder models such as CodeT5 use RoBERTa tokenization. If a
    // stale tokenizer.json remains in a reused model directory, prefer the
    // model's vocab.json and merges.txt files instead.
    if encoder_decoder && has_roberta_files {
        return build_roberta_tokenizer(dir, &vocab, &merges);
    }
    if path.is_file() {
        return Tokenizer::from_file(&path)
            .map_err(|error| SummaryError::Unavailable(format!("tokenizer load failed: {error}")));
    }
    if has_roberta_files {
        return build_roberta_tokenizer(dir, &vocab, &merges);
    }
    Err(SummaryError::Unavailable(format!(
        "tokenizer file not found: {} (or vocab.json and merges.txt)",
        path.display()
    )))
}

fn build_roberta_tokenizer(
    dir: &Path,
    vocab: &Path,
    merges: &Path,
) -> Result<Tokenizer, SummaryError> {
    // The tokenizers crate only reads tokenizer.json directly. RoBERTa-style
    // repositories that ship vocab.json and merges.txt can use the same
    // ByteLevel BPE tokenizer constructed here.
    let vocab_path = vocab.to_str().ok_or_else(|| {
        SummaryError::Unavailable("vocab.json path is not valid UTF-8".to_owned())
    })?;
    let merges_path = merges.to_str().ok_or_else(|| {
        SummaryError::Unavailable("merges.txt path is not valid UTF-8".to_owned())
    })?;
    let bpe = BPE::from_file(vocab_path, merges_path)
        .build()
        .map_err(|error| SummaryError::Unavailable(format!("tokenizer load failed: {error}")))?;
    let processing = roberta_processing(dir, vocab)?;
    let mut tokenizer = Tokenizer::new(bpe);
    tokenizer.with_pre_tokenizer(Some(ByteLevel::new(false, true, true)));
    tokenizer.with_decoder(Some(ByteLevel::new(true, true, true)));
    tokenizer.with_post_processor(Some(processing.add_prefix_space(false)));
    let added = load_added_tokens(dir);
    if !added.is_empty() {
        tokenizer.add_special_tokens(&added);
    }
    Ok(tokenizer)
}

fn roberta_processing(dir: &Path, vocab: &Path) -> Result<RobertaProcessing, SummaryError> {
    let vocab_text = std::fs::read_to_string(vocab).map_err(|error| {
        SummaryError::Unavailable(format!("tokenizer vocabulary load failed: {error}"))
    })?;
    let vocab_value: serde_json::Value = serde_json::from_str(&vocab_text).map_err(|error| {
        SummaryError::Unavailable(format!("tokenizer vocabulary parse failed: {error}"))
    })?;
    let vocab_map = vocab_value.as_object().ok_or_else(|| {
        SummaryError::Unavailable("tokenizer vocabulary must be a JSON object".to_owned())
    })?;
    let config = std::fs::read_to_string(dir.join("tokenizer_config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let bos_token =
        config_token_name(config.as_ref(), "bos_token").unwrap_or_else(|| "<s>".to_owned());
    let eos_token =
        config_token_name(config.as_ref(), "eos_token").unwrap_or_else(|| "</s>".to_owned());
    let special_id = |token: &str| -> Result<u32, SummaryError> {
        vocab_map
            .get(token)
            .and_then(serde_json::Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .or_else(|| config_added_token_id(config.as_ref(), token))
            .ok_or_else(|| {
                SummaryError::Unavailable(format!(
                    "RoBERTa tokenizer vocabulary is missing special token {token}"
                ))
            })
    };
    let bos_id = special_id(&bos_token)?;
    let eos_id = special_id(&eos_token)?;
    Ok(RobertaProcessing::new(
        (eos_token, eos_id),
        (bos_token, bos_id),
    ))
}

fn config_token_name(config: Option<&serde_json::Value>, key: &str) -> Option<String> {
    match config?.get(key)? {
        serde_json::Value::String(token) if !token.trim().is_empty() => Some(token.clone()),
        serde_json::Value::Object(token) => token
            .get("content")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.trim().is_empty())
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn config_added_token_id(config: Option<&serde_json::Value>, token: &str) -> Option<u32> {
    let entries = config?.get("added_tokens_decoder")?.as_object()?;
    entries.iter().find_map(|(id, entry)| {
        let content = entry.get("content").and_then(serde_json::Value::as_str)?;
        (content == token).then(|| id.parse::<u32>().ok()).flatten()
    })
}

fn load_added_tokens(dir: &Path) -> Vec<AddedToken> {
    let Ok(text) = std::fs::read_to_string(dir.join("tokenizer_config.json")) else {
        return default_added_tokens();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return default_added_tokens();
    };
    let Some(entries) = value
        .get("added_tokens_decoder")
        .and_then(serde_json::Value::as_object)
    else {
        return default_added_tokens();
    };
    let mut indexed: Vec<(u64, &serde_json::Value)> = entries
        .iter()
        .filter_map(|(id, entry)| Some((id.parse::<u64>().ok()?, entry)))
        .collect();
    indexed.sort_by_key(|(id, _)| *id);
    let mut tokens = Vec::with_capacity(indexed.len());
    for (_, entry) in indexed {
        let Some(content) = entry.get("content").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let special = entry
            .get("special")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let token = AddedToken::from(content, special)
            .lstrip(
                entry
                    .get("lstrip")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            )
            .rstrip(
                entry
                    .get("rstrip")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            )
            .single_word(
                entry
                    .get("single_word")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            )
            .normalized(
                entry
                    .get("normalized")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
            );
        tokens.push(token);
    }
    if tokens.is_empty() {
        default_added_tokens()
    } else {
        tokens
    }
}

fn default_added_tokens() -> Vec<AddedToken> {
    [
        ("<pad>", false),
        ("<s>", false),
        ("</s>", false),
        ("<unk>", false),
        ("<mask>", true),
    ]
    .into_iter()
    .map(|(token, lstrip)| {
        AddedToken::from(token, true)
            .lstrip(lstrip)
            .normalized(true)
    })
    .collect()
}

fn build_session(path: &Path, threads: usize) -> Result<Session, SummaryError> {
    let mut builder = Session::builder()
        .map_err(ort_error)?
        .with_intra_threads(threads)
        .map_err(ort_error)?
        .with_inter_threads(threads)
        .map_err(ort_error)?;
    builder = builder
        .with_execution_providers([CPU::default().build()])
        .map_err(ort_error)?;
    builder.commit_from_file(path).map_err(ort_error)
}

#[derive(Debug, Default)]
struct ModelMeta {
    decoder_start_id: Option<u32>,
    eos_ids: Vec<u32>,
}

fn load_model_meta(dir: &Path) -> ModelMeta {
    let Ok(text) = std::fs::read_to_string(dir.join("config.json")) else {
        return ModelMeta::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return ModelMeta::default();
    };
    let decoder_start_id = value
        .get("decoder_start_token_id")
        .and_then(serde_json::Value::as_u64)
        .and_then(|id| u32::try_from(id).ok());
    let mut eos_ids = Vec::new();
    match value.get("eos_token_id") {
        Some(serde_json::Value::Array(ids)) => {
            for id in ids {
                if let Some(id) = id.as_u64().and_then(|id| u32::try_from(id).ok()) {
                    eos_ids.push(id);
                }
            }
        }
        Some(id) => {
            if let Some(id) = id.as_u64().and_then(|id| u32::try_from(id).ok()) {
                eos_ids.push(id);
            }
        }
        None => {}
    }
    ModelMeta {
        decoder_start_id,
        eos_ids,
    }
}

impl EncoderDecoderLayout {
    fn inspect(decoder: &Session) -> Result<Self, SummaryError> {
        let input_names: Vec<String> = decoder
            .inputs()
            .iter()
            .map(|input| input.name().to_owned())
            .collect();
        let decoder_input = input_names
            .iter()
            .find(|name| matches!(name.as_str(), "decoder_input_ids" | "input_ids"))
            .or_else(|| {
                input_names
                    .iter()
                    .find(|name| name.contains("decoder_input_ids"))
            })
            .cloned()
            .ok_or_else(|| {
                SummaryError::Unavailable(
                    "encoder-decoder model has no decoder input ids input".to_owned(),
                )
            })?;
        let encoder_hidden = input_names
            .iter()
            .find(|name| name.as_str() == "encoder_hidden_states")
            .or_else(|| {
                input_names
                    .iter()
                    .find(|name| name.contains("encoder_hidden_states"))
            })
            .cloned()
            .ok_or_else(|| {
                SummaryError::Unavailable(
                    "encoder-decoder model has no encoder_hidden_states input".to_owned(),
                )
            })?;
        let decoder_mask = input_names
            .iter()
            .find(|name| name.as_str() == "decoder_attention_mask")
            .cloned();
        let encoder_mask = input_names
            .iter()
            .find(|name| name.as_str() == "encoder_attention_mask")
            .cloned();
        let output_names: Vec<String> = decoder
            .outputs()
            .iter()
            .map(|output| output.name().to_owned())
            .collect();
        let logits_output = output_names
            .iter()
            .find(|name| name.as_str() == "logits")
            .or_else(|| output_names.first())
            .cloned()
            .ok_or_else(|| {
                SummaryError::Unavailable("encoder-decoder model has no outputs".to_owned())
            })?;
        Ok(Self {
            decoder_input,
            decoder_mask,
            encoder_hidden,
            encoder_mask,
            logits_output,
        })
    }
}

impl GraphLayout {
    fn inspect(session: &Session, model_shape: &ModelShape) -> Result<Self, SummaryError> {
        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|input| input.name().to_owned())
            .collect();
        if !input_names.iter().any(|name| name == "input_ids") {
            return Err(SummaryError::Unavailable(
                "model has no input_ids input".to_owned(),
            ));
        }
        let has_attention_mask = input_names.iter().any(|name| name == "attention_mask");
        let has_position_ids = input_names.iter().any(|name| name == "position_ids");
        let output_names: Vec<String> = session
            .outputs()
            .iter()
            .map(|output| output.name().to_owned())
            .collect();
        let logits_output = output_names
            .iter()
            .find(|name| name.as_str() == "logits")
            .or_else(|| output_names.first())
            .cloned()
            .ok_or_else(|| SummaryError::Unavailable("model has no outputs".to_owned()))?;
        let mut cache_inputs = Vec::new();
        let mut initial_cache = Vec::new();
        for input in session.inputs() {
            let name = input.name();
            if !is_cache_input(name) {
                continue;
            }
            let output = present_name(name)
                .filter(|candidate| output_names.iter().any(|name| name == candidate))
                .ok_or_else(|| {
                    SummaryError::Unavailable(format!(
                        "model has cache input {name} without a present output"
                    ))
                })?;
            let dims = initial_cache_dims(input, model_shape)?;
            let element = input.dtype().tensor_type().ok_or_else(|| {
                SummaryError::Unavailable("cache input is not a tensor".to_owned())
            })?;
            let tensor = FloatTensor::zeros(dims.clone(), element)?;
            cache_inputs.push(CacheIO {
                input: name.to_owned(),
                output,
            });
            initial_cache.push(tensor);
        }
        Ok(Self {
            has_attention_mask,
            has_position_ids,
            cache_inputs,
            logits_output,
            initial_cache,
        })
    }
}

fn is_cache_input(name: &str) -> bool {
    name.starts_with("past_key_values") || name.starts_with("past_") || name.starts_with("past.")
}

fn present_name(input: &str) -> Option<String> {
    if let Some(rest) = input.strip_prefix("past_key_values") {
        return Some(format!("present{rest}"));
    }
    if let Some(rest) = input.strip_prefix("past_") {
        return Some(format!("present_{rest}"));
    }
    if let Some(rest) = input.strip_prefix("past.") {
        return Some(format!("present.{rest}"));
    }
    None
}

fn initial_cache_dims(input: &Outlet, model_shape: &ModelShape) -> Result<Dims, SummaryError> {
    let ValueType::Tensor { shape, .. } = input.dtype() else {
        return Err(SummaryError::Unavailable(
            "cache input is not a tensor".to_owned(),
        ));
    };
    let dims: Dims = shape.iter().copied().collect();
    if dims.is_empty() {
        return Err(SummaryError::Unavailable(
            "cache input has no shape".to_owned(),
        ));
    }
    if dims.len() != 4 {
        return Err(SummaryError::Unavailable(format!(
            "unsupported cache input rank {} for {}",
            dims.len(),
            input.name()
        )));
    }
    let mut resolved = Vec::with_capacity(4);
    for (index, dim) in dims.into_iter().enumerate() {
        let value = if index == 2 {
            0
        } else if dim > 0 {
            dim
        } else if index == 0 {
            1
        } else if index == 1 {
            model_shape.kv_heads.ok_or_else(|| {
                SummaryError::Unavailable(
                    "dynamic cache head axis needs num_key_value_heads in config.json".to_owned(),
                )
            })?
        } else {
            model_shape.head_dim.ok_or_else(|| {
                SummaryError::Unavailable(
                    "dynamic cache head_dim axis needs hidden_size and num_attention_heads in config.json"
                        .to_owned(),
                )
            })?
        };
        resolved.push(value);
    }
    Ok(resolved)
}

fn last_row_start(shape: &[i64], data_len: usize) -> Result<usize, SummaryError> {
    let vocab = shape
        .last()
        .copied()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| SummaryError::Inference("bad logits shape".to_owned()))?;
    let seq = if shape.len() >= 3 {
        shape
            .get(shape.len() - 2)
            .copied()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| SummaryError::Inference("bad logits shape".to_owned()))?
    } else {
        1
    };
    let start = seq
        .checked_sub(1)
        .and_then(|last| last.checked_mul(vocab))
        .ok_or_else(|| SummaryError::Inference("bad logits shape".to_owned()))?;
    if start.checked_add(vocab).is_none_or(|end| end > data_len) {
        return Err(SummaryError::Inference("short logits".to_owned()));
    }
    Ok(start)
}

fn tensor_i64(shape: Vec<i64>, data: Vec<i64>) -> Result<DynValue, SummaryError> {
    Tensor::from_array((shape, data))
        .map(Tensor::into_dyn)
        .map_err(ort_error)
}

fn argmax_f32(values: &[f32]) -> Result<u32, SummaryError> {
    let mut best = 0usize;
    let mut best_value = f32::NEG_INFINITY;
    for (index, value) in values.iter().enumerate() {
        if *value > best_value {
            best_value = *value;
            best = index;
        }
    }
    u32::try_from(best).map_err(|_| SummaryError::Inference("token id out of range".to_owned()))
}

#[allow(clippy::needless_pass_by_value)]
fn ort_error<T>(error: ort::Error<T>) -> SummaryError {
    SummaryError::Unavailable(error.to_string())
}

fn infer_error(error: std::num::TryFromIntError) -> SummaryError {
    SummaryError::Inference(error.to_string())
}

pub use crate::config::default_model_dir;
