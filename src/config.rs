//! Layered configuration loader (`~/.velox/config.json` and `.velox/config.json`).
//!
//! Precedence (lowest to highest): built-in defaults < global config < project config < CLI flags.

use std::fs;
use std::path::{Path, PathBuf};

use crate::agent::PermissionMode;
use crate::json::Value;
use crate::tools::ToolProfile;
use crate::ui::ThinkMode;

#[derive(Debug, Clone)]
pub struct VeloxConfig {
    pub model: Option<String>,
    pub server: Option<String>,
    pub max_ctx: u32,
    pub max_tokens: u32,
    pub temperature: f32,
    pub max_steps: usize,
    pub mode: PermissionMode,
    pub profile: ToolProfile,
    pub think_mode: ThinkMode,
    pub mobile: bool,
    pub show_stats: bool,
    pub swarm_enabled: bool,
    pub max_workers: usize,
    pub subagent_steps: usize,
    pub subagent_ctx: u32,
    pub auto_compact_pct: u32,
    pub allow_tools: Vec<String>,
    pub deny_tools: Vec<String>,
    pub system_prompt: Option<String>,
    pub loaded_paths: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl Default for VeloxConfig {
    fn default() -> Self {
        Self {
            model: None,
            server: None,
            max_ctx: 8192,
            max_tokens: 1024,
            temperature: 0.3,
            max_steps: 12,
            mode: PermissionMode::Ask,
            profile: ToolProfile::Coding,
            think_mode: ThinkMode::Compact,
            mobile: false,
            show_stats: true,
            swarm_enabled: true,
            max_workers: 4,
            subagent_steps: 6,
            subagent_ctx: 4096,
            auto_compact_pct: 82,
            allow_tools: Vec::new(),
            deny_tools: Vec::new(),
            system_prompt: None,
            loaded_paths: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

impl VeloxConfig {
    pub fn global_path() -> Option<PathBuf> {
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".velox/config.json"))
    }

    pub fn project_path(cwd: &Path) -> PathBuf {
        cwd.join(".velox/config.json")
    }

    /// Loads defaults merged with `~/.velox/config.json` and `<cwd>/.velox/config.json`.
    pub fn load_layered(cwd: &Path) -> Self {
        let mut cfg = Self::default();
        if let Some(global) = Self::global_path()
            && global.is_file()
            && let Err(e) = cfg.apply_file(&global)
        {
            cfg.warnings
                .push(format!("failed to load {}: {e}", global.display()));
        }
        let project = Self::project_path(cwd);
        if project.is_file()
            && let Err(e) = cfg.apply_file(&project)
        {
            cfg.warnings
                .push(format!("failed to load {}: {e}", project.display()));
        }
        cfg
    }

    pub fn apply_file(&mut self, path: &Path) -> Result<(), String> {
        let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
        self.apply_json(&raw)?;
        self.loaded_paths.push(path.to_path_buf());
        Ok(())
    }

    pub fn apply_json(&mut self, raw: &str) -> Result<(), String> {
        let v = Value::parse(raw)?;
        if v.as_object().is_none() {
            return Err("config root must be a JSON object".to_string());
        }
        if let Some(s) = v.get_str("model")
            && !s.trim().is_empty()
        {
            self.model = Some(s.trim().to_string());
        }
        if let Some(s) = v.get_str("server")
            && !s.trim().is_empty()
        {
            self.server = Some(s.trim().to_string());
        }
        if let Some(n) = v.get_u64("max_ctx") {
            self.max_ctx = (n.min(u32::MAX as u64) as u32).clamp(1024, 131_072);
        }
        if let Some(n) = v.get_u64("max_tokens") {
            self.max_tokens = (n.min(u32::MAX as u64) as u32).clamp(64, 16_384);
        }
        if let Some(x) = v.get("temperature") {
            match x {
                Value::Number(n) if n.is_finite() => {
                    self.temperature = (*n as f32).clamp(0.0, 2.0);
                }
                _ => self
                    .warnings
                    .push("ignoring invalid 'temperature' (expected finite number)".to_string()),
            }
        }
        if let Some(n) = v.get_usize("max_steps") {
            self.max_steps = n.clamp(1, 64);
        }
        if let Some(raw_m) = v.get_str("mode") {
            if let Some(m) = PermissionMode::parse(raw_m) {
                self.mode = m;
            } else {
                self.warnings.push(format!(
                    "ignoring invalid 'mode' value '{raw_m}' (expected ask|auto|yolo)"
                ));
            }
        }
        if let Some(raw_p) = v.get_str("profile") {
            if let Some(p) = ToolProfile::parse(raw_p) {
                self.profile = p;
            } else {
                self.warnings.push(format!(
                    "ignoring invalid 'profile' value '{raw_p}' (expected minimal|coding|full)"
                ));
            }
        }
        if let Some(raw_t) = v.get_str("think_mode") {
            if let Some(t) = ThinkMode::parse(raw_t) {
                self.think_mode = t;
            } else {
                self.warnings.push(format!(
                    "ignoring invalid 'think_mode' value '{raw_t}' (expected compact|full|off)"
                ));
            }
        }
        if let Some(b) = v.get_bool("mobile") {
            self.mobile = b;
        }
        if let Some(b) = v.get_bool("show_stats") {
            self.show_stats = b;
        }
        if let Some(b) = v.get_bool("swarm_enabled") {
            self.swarm_enabled = b;
        }
        if let Some(n) = v.get_usize("max_workers") {
            self.max_workers = n.clamp(1, 8);
        }
        if let Some(n) = v.get_usize("subagent_steps") {
            self.subagent_steps = n.clamp(1, 20);
        }
        if let Some(n) = v.get_u64("subagent_ctx") {
            self.subagent_ctx = (n.min(u32::MAX as u64) as u32).clamp(512, 131_072);
        }
        if let Some(n) = v.get_u64("auto_compact_pct") {
            self.auto_compact_pct = (n.min(u32::MAX as u64) as u32).clamp(0, 98);
        }
        if let Some(arr) = v.get("allow_tools").and_then(|x| x.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let clean = s.trim().to_string();
                    if !clean.is_empty() && !self.allow_tools.contains(&clean) {
                        self.allow_tools.push(clean);
                    }
                }
            }
        }
        if let Some(arr) = v.get("deny_tools").and_then(|x| x.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let clean = s.trim().to_string();
                    if !clean.is_empty() && !self.deny_tools.contains(&clean) {
                        self.deny_tools.push(clean);
                    }
                }
            }
        }
        if let Some(s) = v.get_str("system_prompt")
            && !s.trim().is_empty()
        {
            self.system_prompt = Some(s.to_string());
        }
        Ok(())
    }

    pub fn write_starter_project_config(cwd: &Path) -> Result<PathBuf, String> {
        let path = Self::project_path(cwd);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut obj = Value::object();
        obj.insert("max_ctx", Value::from(8192u64));
        obj.insert("max_tokens", Value::from(1024u64));
        obj.insert("temperature", Value::from(0.3));
        obj.insert("max_steps", Value::from(12u64));
        obj.insert("mode", Value::from("ask"));
        obj.insert("profile", Value::from("coding"));
        obj.insert("think_mode", Value::from("compact"));
        obj.insert("auto_compact_pct", Value::from(82u64));
        obj.insert("allow_tools", Value::Array(Vec::new()));
        obj.insert("deny_tools", Value::Array(Vec::new()));
        let json = obj.to_json_pretty();
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(path)
    }

    pub fn format_summary(&self) -> String {
        let mut lines = vec![
            format!("model:            {}", self.model.as_deref().unwrap_or("(auto)")),
            format!("server:           {}", self.server.as_deref().unwrap_or("(native metal-lm)")),
            format!("max_ctx:          {}", self.max_ctx),
            format!("max_tokens:       {}", self.max_tokens),
            format!("temperature:      {:.2}", self.temperature),
            format!("max_steps:        {}", self.max_steps),
            format!("mode:             {}", self.mode.as_str()),
            format!("profile:          {}", self.profile.as_str()),
            format!("think_mode:       {}", self.think_mode.as_str()),
            format!("mobile:           {}", self.mobile),
            format!("auto_compact_pct: {}%", self.auto_compact_pct),
            format!(
                "allow_tools:      {}",
                if self.allow_tools.is_empty() {
                    "(none)".to_string()
                } else {
                    self.allow_tools.join(", ")
                }
            ),
            format!(
                "deny_tools:       {}",
                if self.deny_tools.is_empty() {
                    "(none)".to_string()
                } else {
                    self.deny_tools.join(", ")
                }
            ),
        ];
        if !self.loaded_paths.is_empty() {
            let paths: Vec<String> = self
                .loaded_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            lines.push(format!("loaded from:      {}", paths.join(", ")));
        } else {
            lines.push("loaded from:      (built-in defaults)".to_string());
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_json_overrides_and_tool_lists() {
        let mut cfg = VeloxConfig::default();
        cfg.apply_json(
            r#"{
                "max_ctx": 16384,
                "temperature": 0.15,
                "mode": "auto",
                "profile": "full",
                "think_mode": "full",
                "auto_compact_pct": 75,
                "allow_tools": ["web_search", "web_fetch"],
                "deny_tools": ["bash"]
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.max_ctx, 16384);
        assert!((cfg.temperature - 0.15).abs() < 1e-5);
        assert_eq!(cfg.mode, PermissionMode::Auto);
        assert_eq!(cfg.profile, ToolProfile::Full);
        assert_eq!(cfg.think_mode, ThinkMode::Full);
        assert_eq!(cfg.auto_compact_pct, 75);
        assert_eq!(cfg.allow_tools, vec!["web_search", "web_fetch"]);
        assert_eq!(cfg.deny_tools, vec!["bash"]);
    }

    #[test]
    fn clamps_out_of_range_values() {
        let mut cfg = VeloxConfig::default();
        cfg.apply_json(r#"{"max_ctx": 10, "max_steps": 999, "auto_compact_pct": 120}"#)
            .unwrap();
        assert_eq!(cfg.max_ctx, 1024);
        assert_eq!(cfg.max_steps, 64);
        assert_eq!(cfg.auto_compact_pct, 98);
    }

    #[test]
    fn prevents_u32_truncation_and_records_warnings() {
        let mut cfg = VeloxConfig::default();
        cfg.apply_json(
            r#"{
                "max_ctx": 4294967297,
                "max_tokens": 9999999999,
                "subagent_ctx": 999999999,
                "temperature": "hot",
                "mode": "bogus",
                "profile": "bogus",
                "think_mode": "bogus"
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.max_ctx, 131_072);
        assert_eq!(cfg.max_tokens, 16_384);
        assert_eq!(cfg.subagent_ctx, 131_072);
        assert_eq!(cfg.warnings.len(), 4);
        assert!(cfg.apply_json("[]").is_err());
    }

    #[test]
    fn load_layered_reports_malformed_project_config() {
        let dir = std::env::temp_dir().join(format!("velox_cfg_warn_{}", std::process::id()));
        let cfg_dir = dir.join(".velox");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("config.json"), "{not valid json").unwrap();
        let cfg = VeloxConfig::load_layered(&dir);
        assert!(!cfg.warnings.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
