//! Dashboards are YAML files of SQL panels. Built-ins ship in the binary; files in the user's
//! dashboards directory are added and replace built-ins with the same id.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PanelType {
    Stat,
    Gauge,
    Line,
    Area,
    Bar,
    Bargauge,
    Donut,
    Table,
    Sparklines,
}

fn default_w() -> u8 {
    3
}
fn default_h() -> u8 {
    1
}
fn default_refresh() -> u32 {
    15
}
fn default_range() -> String {
    "6h".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub name: String,
    pub label: String,
    pub sql: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(rename = "type")]
    pub kind: PanelType,
    pub sql: String,
    #[serde(default = "default_w")]
    pub w: u8,
    #[serde(default = "default_h")]
    pub h: u8,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub stack: bool,
    #[serde(default)]
    pub dual_axis: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dashboard {
    #[serde(default)]
    pub id: String,
    pub title: String,
    #[serde(default = "default_refresh")]
    pub refresh_s: u32,
    #[serde(default = "default_range")]
    pub range: String,
    #[serde(default)]
    pub filters: Vec<Filter>,
    pub panels: Vec<Panel>,
}

pub fn parse(id: &str, yaml: &str) -> Result<Dashboard, String> {
    let mut d: Dashboard = serde_yaml_ng::from_str(yaml).map_err(|e| format!("{id}: {e}"))?;
    d.id = id.to_string();
    for p in &mut d.panels {
        p.w = p.w.clamp(1, 12);
        p.h = p.h.clamp(1, 4);
    }
    Ok(d)
}

const BUILTIN: [(&str, &str); 3] = [
    ("overview", include_str!("../dashboards/overview.yaml")),
    ("t3", include_str!("../dashboards/t3.yaml")),
    ("t3-workflow", include_str!("../dashboards/t3-workflow.yaml")),
];

pub fn builtin() -> Vec<Dashboard> {
    BUILTIN.iter().map(|(id, y)| parse(id, y).expect("built-in dashboard parses")).collect()
}

/// Built-ins plus `*.yaml` files from `dir`. Files that fail to parse are reported, not fatal.
pub fn load_all(dir: Option<&Path>) -> (Vec<Dashboard>, Vec<String>) {
    let mut out = builtin();
    let mut errors = Vec::new();
    let Some(dir) = dir else { return (out, errors) };
    let Ok(entries) = std::fs::read_dir(dir) else { return (out, errors) };
    let mut paths: Vec<_> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if !matches!(p.extension().and_then(|e| e.to_str()), Some("yaml" | "yml")) {
            continue;
        }
        let id = p.file_stem().and_then(|s| s.to_str()).unwrap_or("dashboard").to_string();
        match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|y| parse(&id, &y)) {
            Ok(d) => {
                out.retain(|x| x.id != d.id);
                out.push(d);
            }
            Err(e) => errors.push(format!("{}: {e}", p.display())),
        }
    }
    (out, errors)
}
