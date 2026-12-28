use std::{env, fs, path::PathBuf, process};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub lumi_port: String,
    pub input_port: String,
    pub lights_port: String,
    pub base_note: u8,
    pub key_count: u8,
    pub block_span: u8,
    pub serial_order: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            lumi_port: "LUMI Keys BLOCK".to_string(),
            input_port: "LUMI Keys".to_string(),
            lights_port: "LUMI Lights".to_string(),
            base_note: 36,
            key_count: 24,
            block_span: 24,
            serial_order: Vec::new(),
        }
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("LUMI_BRIDGE_SETTINGS") {
        return Ok(PathBuf::from(path));
    }

    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .context("home directory is not set; set LUMI_BRIDGE_SETTINGS explicitly")?;

    #[cfg(target_os = "macos")]
    {
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("LUMI Bridge")
            .join("settings.json"))
    }

    #[cfg(target_os = "windows")]
    {
        let root = env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"));
        Ok(root.join("LUMI Bridge").join("settings.json"))
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let root = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(root.join("lumi-bridge").join("settings.json"))
    }
}

pub fn load_config() -> Result<Config> {
    let path = default_config_path()?;

    if path.exists() {
        let data = fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let config = serde_json::from_str(&data)
            .with_context(|| format!("could not parse {}", path.display()))?;
        return Ok(config);
    }

    let config = Config::default();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }

    let contents = serde_json::to_string_pretty(&config)? + "\n";
    let tmp_path = path.with_extension(format!("json.tmp.{}", process::id()));
    fs::write(&tmp_path, contents)
        .with_context(|| format!("could not write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, &path).with_context(|| {
        let _ = fs::remove_file(&tmp_path);
        format!("could not replace {}", path.display())
    })?;

    Ok(config)
}
