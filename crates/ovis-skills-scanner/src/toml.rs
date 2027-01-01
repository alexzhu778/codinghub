use serde_json::Value;

#[derive(Debug)]
pub struct TomlError(pub String);

pub fn parse_toml(input: &str) -> Result<Value, TomlError> {
    let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    ovis_config_readers::toml_parser::parse_toml(input).map_err(|e| TomlError(e.to_string()))
}
