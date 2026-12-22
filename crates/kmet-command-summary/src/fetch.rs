//! Explicit model fetch helper. Never called during a turn.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::config::{ModelPreset, SummaryConfig};
use crate::error::SummaryError;

/// Downloaded model directory and files written into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResult {
    /// Directory containing the downloaded model and tokenizer files.
    pub target_dir: PathBuf,
    /// Files downloaded into `target_dir`.
    pub files: Vec<PathBuf>,
}

/// Download one model file from the Hugging Face Hub into `target_dir`.
pub fn fetch_model_file(
    repo_id: &str,
    revision: &str,
    remote_file: &str,
    target_dir: &Path,
) -> Result<PathBuf, SummaryError> {
    let file_name = Path::new(remote_file)
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| SummaryError::Unavailable("bad remote file name".to_owned()))?;
    fetch_model_file_as(repo_id, revision, remote_file, file_name, target_dir, false)
}

/// Download one model file from the Hugging Face Hub into `target_dir` under `local_name`.
pub fn fetch_model_file_as(
    repo_id: &str,
    revision: &str,
    remote_file: &str,
    local_name: &str,
    target_dir: &Path,
    show_progress: bool,
) -> Result<PathBuf, SummaryError> {
    validate_local_file_name(local_name)?;
    std::fs::create_dir_all(target_dir)?;
    let api = hf_hub::api::sync::ApiBuilder::new()
        .with_progress(show_progress)
        .build()
        .map_err(|error| SummaryError::Unavailable(error.to_string()))?;
    let model = api.repo(hf_hub::Repo::with_revision(
        repo_id.to_owned(),
        hf_hub::RepoType::Model,
        revision.to_owned(),
    ));
    let cached = model
        .get(remote_file)
        .map_err(|error| SummaryError::Unavailable(error.to_string()))?;
    let target = target_dir.join(local_name);
    if cached != target {
        std::fs::copy(&cached, &target)?;
    }
    Ok(target)
}

/// Download all required files for `preset` into `target_dir` and verify the layout.
pub fn fetch_model(
    preset: &ModelPreset,
    target_dir: &Path,
    show_progress: bool,
) -> Result<FetchResult, SummaryError> {
    validate_local_file_name(&preset.model_file)?;
    std::fs::create_dir_all(target_dir)?;
    let preset_files = preset.files();
    let mut files = Vec::with_capacity(preset_files.len());
    if !preset.fetch_tokenizer_json {
        let stale = target_dir.join("tokenizer.json");
        if stale.is_file() {
            let _ = std::fs::remove_file(stale);
        }
    }
    for (remote_file, local_name) in preset_files {
        let path = fetch_model_file_as(
            &preset.repo_id,
            &preset.revision,
            remote_file,
            local_name,
            target_dir,
            show_progress,
        )?;
        files.push(path);
    }
    let config = SummaryConfig {
        model_dir: Some(target_dir.to_path_buf()),
        model_file: preset.model_file.clone(),
        ..SummaryConfig::default()
    };
    config.require_model_dir()?;
    Ok(FetchResult {
        target_dir: target_dir.to_path_buf(),
        files,
    })
}

fn validate_local_file_name(name: &str) -> Result<(), SummaryError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(SummaryError::Unavailable("bad local file name".to_owned()));
    }
    let path = Path::new(name);
    if path.components().count() != 1 || path.file_name() != Some(OsStr::new(name)) {
        return Err(SummaryError::Unavailable(format!(
            "local file name must not contain path separators: {name}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_local_file_name;

    #[test]
    fn rejects_invalid_local_file_names() {
        assert!(validate_local_file_name("model_q4f16.onnx").is_ok());
        assert!(validate_local_file_name("").is_err());
        assert!(validate_local_file_name(".").is_err());
        assert!(validate_local_file_name("..").is_err());
        assert!(validate_local_file_name("onnx/model_q4f16.onnx").is_err());
    }
}
