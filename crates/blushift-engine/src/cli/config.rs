use std::path::Path;

use blushift_core::cli::{self as core_cli, CliContext, CliOutcome, ConfigInput, ConfigValidation};

use crate::headless_daemon::config::{load_settings_strict, parse_settings_strict};

pub(super) fn run(args: &[String], context: &CliContext, stdin: Option<&str>) -> CliOutcome {
    core_cli::run_config_with_validator(args, context, stdin, validate)
}

fn validate(input: ConfigInput<'_>) -> Result<ConfigValidation, String> {
    let loaded = match input {
        ConfigInput::File(path) => load_settings_strict(path),
        ConfigInput::Stdin(bytes) => parse_settings_strict(bytes, Path::new("stdin")),
    }
    .map_err(|error| error.message)?;

    let warnings = loaded
        .warning
        .as_deref()
        .unwrap_or_default()
        .split('；')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    Ok(ConfigValidation {
        normalized: serde_json::to_value(loaded.settings).expect("Headless settings serialize"),
        warnings,
        invalid_reason: None,
    })
}
