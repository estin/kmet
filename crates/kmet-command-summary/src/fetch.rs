//! Explicit model fetch helper. Never called during a turn.

use std::path::Path;

use crate::error::SummaryError;

/// Download one model file from the Hugging Face Hub into `target_dir`.
pub fn fetch_model_file(
    repo_id: &str,
    revision: &str,
    remote_file: &str,
    target_dir: &Path,
) -> Result<std::path::PathBuf, SummaryError> {
    std::fs::create_dir_all(target_dir)?;
    let api = hf_hub::api::sync::ApiBuilder::new()
        .with_progress(false)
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
    let file_name = Path::new(remote_file)
        .file_name()
        .ok_or_else(|| SummaryError::Unavailable("bad remote file name".to_owned()))?;
    let target = target_dir.join(file_name);
    if cached != target {
        std::fs::copy(&cached, &target)?;
    }
    Ok(target)
}
