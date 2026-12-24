use maho_ai::utils::gcloud::adc_path;
use maho_ai::utils::provider_env::get_provider_env_value;

pub fn get_provider_login_help() -> String {
    let docs = std::path::PathBuf::from(crate::config::get_docs_path());
    format!(
        "Use /login to log into a provider via OAuth or API key. See:\n  {}\n  {}",
        docs.join("providers.md").display(),
        docs.join("models.md").display()
    )
}

pub fn format_no_models_available_message() -> String {
    // A key helper that hung is a likely reason, and nothing else would name it.
    let hung: String = crate::resolve_config_command::command_timeout_reports()
        .iter()
        .map(|report| format!("No key from shell command: {report}. "))
        .collect();
    format!("No models available. {hung}{}", get_provider_login_help())
}
pub fn format_no_model_selected_message() -> String {
    format!(
        "No model selected.\n\n{}\n\nThen use /model to select a model.",
        get_provider_login_help()
    )
}
pub fn format_no_api_key_found_message(provider: &str) -> String {
    let display = if provider == "unknown" {
        "the selected model"
    } else {
        provider
    };
    let vertex = if provider == "google-vertex" {
        vertex_credentials_help(|name| get_provider_env_value(name, None))
    } else {
        String::new()
    };
    format!(
        "No API key found for {display}.\n\n{vertex}{}",
        get_provider_login_help()
    )
}

/// The credential file google-vertex looked for: no key is needed when it exists.
fn vertex_credentials_help(lookup: impl Fn(&str) -> Option<String>) -> String {
    let (path, origin) = match lookup("GOOGLE_APPLICATION_CREDENTIALS") {
        Some(path) => (path, "named by GOOGLE_APPLICATION_CREDENTIALS"),
        None => match adc_path(cfg!(windows), lookup) {
            Some(path) => (
                path.display().to_string(),
                "written by `gcloud auth application-default login`",
            ),
            None => return String::new(),
        },
    };
    format!(
        "Without a key it needs GOOGLE_CLOUD_PROJECT, GOOGLE_CLOUD_LOCATION and the credential file {path} ({origin}).\n\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_help_names_the_credential_file() {
        let dir = std::path::Path::new("/cfg");
        let folder = |name: &str| (name == "CLOUDSDK_CONFIG").then(|| "/cfg".to_owned());
        let default = dir.join("application_default_credentials.json");
        assert!(vertex_credentials_help(folder).contains(&default.display().to_string()));
        let explicit =
            |name: &str| (name == "GOOGLE_APPLICATION_CREDENTIALS").then(|| "/key.json".to_owned());
        assert!(vertex_credentials_help(explicit).contains("/key.json"));
    }
}
