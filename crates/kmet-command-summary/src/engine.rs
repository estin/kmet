//! ONNX Runtime and tokenizer engine. Compiled only with the `inference` feature.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use half::f16;
use ort::ep::CPU;
use ort::session::Session;
use ort::value::{DynValue, Outlet, Tensor, TensorElementType, ValueType};
use tokenizers::Tokenizer;

use crate::config::SummaryConfig;
use crate::error::SummaryError;
use crate::prompt::prompt_parts;
use crate::service::{Engine, InferenceRequest};

/// Local engine that owns one ONNX session and one tokenizer.
pub struct OnnxEngine {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    eos_ids: Vec<u32>,
    layout: GraphLayout,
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
        let dir = config.require_model_dir()?;
        let model_path = dir.join(&config.model_file);
        let tokenizer_path = dir.join("tokenizer.json");
        let threads = config.worker_threads.max(1);
        let mut builder = Session::builder()
            .map_err(ort_error)?
            .with_intra_threads(threads)
            .map_err(ort_error)?
            .with_inter_threads(threads)
            .map_err(ort_error)?;
        builder = builder
            .with_execution_providers([CPU::default().build()])
            .map_err(ort_error)?;
        let session = builder.commit_from_file(&model_path).map_err(ort_error)?;
        let model_shape = load_model_shape(dir);
        let layout = GraphLayout::inspect(&session, &model_shape)?;
        let tokenizer = Tokenizer::from_file(&tokenizer_path).map_err(|error| {
            SummaryError::Unavailable(format!("tokenizer load failed: {error}"))
        })?;
        let mut eos_ids = Vec::new();
        for token in ["<|im_end|>", "<|endoftext|>", "</s>"] {
            if let Some(id) = tokenizer.token_to_id(token) {
                eos_ids.push(id);
            }
        }
        Ok(Self {
            session: Mutex::new(session),
            tokenizer,
            eos_ids,
            layout,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn generate(&self, request: &InferenceRequest) -> Result<String, SummaryError> {
        let deadline = Instant::now() + Duration::from_millis(request.limits.timeout_ms);
        let (prefix, command, suffix) = prompt_parts(&request.command, request.cwd.as_deref());
        let prefix_enc = self
            .tokenizer
            .encode(prefix, true)
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        let command_enc = self
            .tokenizer
            .encode(command, false)
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        let suffix_enc = self
            .tokenizer
            .encode(suffix, false)
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        let max_input = request.limits.max_input_tokens;
        let prefix_ids = prefix_enc.get_ids();
        let suffix_ids = suffix_enc.get_ids();
        let command_budget = max_input.saturating_sub(prefix_ids.len() + suffix_ids.len());
        let command_ids = &command_enc.get_ids()[..command_enc.get_ids().len().min(command_budget)];
        let mut prompt_ids: Vec<i64> =
            Vec::with_capacity(prefix_ids.len() + command_ids.len() + suffix_ids.len());
        prompt_ids.extend(prefix_ids.iter().map(|id| i64::from(*id)));
        prompt_ids.extend(command_ids.iter().map(|id| i64::from(*id)));
        prompt_ids.extend(suffix_ids.iter().map(|id| i64::from(*id)));
        if prompt_ids.len() > max_input {
            prompt_ids.truncate(max_input);
        }
        if prompt_ids.is_empty() {
            return Err(SummaryError::Inference("empty prompt".to_owned()));
        }
        let max_new = request.limits.max_new_tokens;
        let mut generated: Vec<u32> = Vec::new();
        let mut cache: Vec<FloatTensor> = self.layout.initial_cache.clone();
        let mut session = self
            .session
            .lock()
            .map_err(|error| SummaryError::Inference(error.to_string()))?;
        for _step in 0..max_new {
            if Instant::now() >= deadline {
                return Err(SummaryError::Timeout);
            }
            let (step_ids, past_len) = if self.layout.cache_inputs.is_empty() {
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
            if self.layout.has_attention_mask {
                let mask = vec![1_i64; total_len];
                inputs.push((
                    "attention_mask".to_owned(),
                    tensor_i64(
                        vec![1, i64::try_from(total_len).map_err(infer_error)?],
                        mask,
                    )?,
                ));
            }
            if self.layout.has_position_ids {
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
            for (index, cache_input) in self.layout.cache_inputs.iter().enumerate() {
                let value = cache.get(index).cloned().ok_or_else(|| {
                    SummaryError::Inference("missing initial cache tensor".to_owned())
                })?;
                inputs.push((cache_input.input.clone(), value.into_value()?));
            }
            let outputs = session
                .run(inputs)
                .map_err(|error| SummaryError::Inference(error.to_string()))?;
            let next_token = {
                let logits = outputs.get(&self.layout.logits_output).ok_or_else(|| {
                    SummaryError::Inference(format!(
                        "missing logits output {}",
                        self.layout.logits_output
                    ))
                })?;
                FloatTensor::extract(logits)?.argmax_last_row()?
            };
            if self.eos_ids.contains(&next_token) {
                break;
            }
            generated.push(next_token);
            if self.layout.cache_inputs.is_empty() {
                prompt_ids.push(i64::from(next_token));
            } else if generated.len() < max_new {
                for (index, cache_input) in self.layout.cache_inputs.iter().enumerate() {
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

/// Default model directory under the user cache directory.
#[must_use]
pub fn default_model_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
        .map(|base| base.join("kmet").join("command-summary-model"))
}
