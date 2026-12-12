//! Client identity is independent of the upstream model, provider and caller key.
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const UNKNOWN: &str = "未知客户端";

fn normalized(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_'))
        .flat_map(char::to_lowercase)
        .collect()
}

// The first alias is also the display name used by the bundled HUD.
pub fn known(name: &str) -> Option<&'static str> {
    #[derive(Deserialize)]
    struct Rules {
        rules: Vec<Rule>,
    }
    #[derive(Deserialize)]
    struct Rule {
        agents: Vec<String>,
    }
    static NAMES: OnceLock<HashMap<String, String>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let rules: Rules = serde_json::from_str(include_str!("../../../ui/source-icons.json"))
            .expect("来源规则格式错误");
        let mut names = HashMap::new();
        for rule in rules.rules {
            if let Some(first) = rule.agents.first() {
                for alias in &rule.agents {
                    names
                        .entry(normalized(alias))
                        .or_insert_with(|| first.clone());
                }
            }
        }
        names
    });
    let name = name.trim();
    let product = name.split_once('/').map_or(name, |(product, version)| {
        if version.starts_with(|c: char| c.is_ascii_digit()) {
            product
        } else {
            name
        }
    });
    names.get(&normalized(product)).map(String::as_str)
}

pub fn label(value: &str) -> &str {
    let name = value.trim();
    if name.is_empty() || name == "Agent 未提供" {
        UNKNOWN
    } else {
        known(name).unwrap_or(name)
    }
}

// Only explicit labels can introduce arbitrary names. Never expose raw user agents.
pub fn resolve<'a>(
    harness: &'a str,
    agent: &'a str,
    hints: impl IntoIterator<Item = &'a str>,
) -> &'a str {
    if !harness.trim().is_empty() {
        return label(harness);
    }
    let agent = label(agent);
    if agent != UNKNOWN && !matches!(agent, "Codex" | "Antigravity") {
        return agent;
    }
    hints.into_iter().find_map(known).unwrap_or(agent)
}

/// Existing source keys are JSON pairs. A Harness selection covers all callers.
pub fn matches(scope: &str, agent: &str, source_key: &str) -> bool {
    scope
        .strip_prefix("harness:")
        .map_or(scope == source_key, |name| name == agent)
}
