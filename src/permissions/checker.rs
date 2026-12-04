//! PermissionChecker — mode matrix + rule overlay + directory scoping.
//!

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use once_cell::sync::Lazy;
use serde_json::Value;

use super::rules::{
    evaluate_rules, parse_rule_checked, ParsedRule, PermissionConfig, PermissionRule, RuleDecision,
};
use crate::config::loader::{ApprovalMode, PermissionsLayer};
use crate::types::ToolDefinition;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolCategory {
    Read,
    Write,
    Execute,
    Network,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDecision {
    pub decision: Decision,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

static TOOL_CATEGORIES: Lazy<HashMap<&'static str, ToolCategory>> = Lazy::new(|| {
    let mut m = HashMap::new();
    m.insert("read_file", ToolCategory::Read);
    m.insert("glob", ToolCategory::Read);
    m.insert("grep", ToolCategory::Read);
    m.insert("ask_user", ToolCategory::Read);
    m.insert("write_file", ToolCategory::Write);
    m.insert("edit_file", ToolCategory::Write);
    m.insert("save_memory", ToolCategory::Write);
    m.insert("bash", ToolCategory::Execute);
    m.insert("web_fetch", ToolCategory::Network);
    m
});

const PATH_ARG_TOOLS: &[&str] = &["read_file", "write_file", "edit_file", "glob", "grep"];

fn mode_matrix(mode: ApprovalMode) -> [(ToolCategory, Decision); 4] {
    match mode {
        ApprovalMode::Plan => [
            (ToolCategory::Read, Decision::Allow),
            (ToolCategory::Network, Decision::Allow),
            (ToolCategory::Write, Decision::Deny),
            (ToolCategory::Execute, Decision::Deny),
        ],
        ApprovalMode::Suggest => [
            (ToolCategory::Read, Decision::Allow),
            (ToolCategory::Network, Decision::Allow),
            (ToolCategory::Write, Decision::Ask),
            (ToolCategory::Execute, Decision::Ask),
        ],
        ApprovalMode::AutoEdit => [
            (ToolCategory::Read, Decision::Allow),
            (ToolCategory::Network, Decision::Allow),
            (ToolCategory::Write, Decision::Allow),
            (ToolCategory::Execute, Decision::Ask),
        ],
        ApprovalMode::FullAuto | ApprovalMode::Yolo => [
            (ToolCategory::Read, Decision::Allow),
            (ToolCategory::Network, Decision::Allow),
            (ToolCategory::Write, Decision::Allow),
            (ToolCategory::Execute, Decision::Allow),
        ],
    }
}

fn lookup_matrix(matrix: &[(ToolCategory, Decision); 4], category: ToolCategory) -> Decision {
    for (cat, dec) in matrix {
        if *cat == category {
            return *dec;
        }
    }
    Decision::Ask
}

pub fn read_only_tool_filter(tools: &[ToolDefinition]) -> Vec<ToolDefinition> {
    tools
        .iter()
        .filter(|t| {
            let cat = TOOL_CATEGORIES
                .get(t.function.name.as_str())
                .copied()
                .unwrap_or(ToolCategory::Execute);
            matches!(cat, ToolCategory::Read | ToolCategory::Network)
        })
        .cloned()
        .collect()
}

pub struct PermissionChecker {
    validation_error: Option<String>,
    mode: ApprovalMode,
    always_allowed: HashSet<String>,
    merged_rules: Option<PermissionConfig>,
    project_dir: Option<PathBuf>,
    approved_actions: Vec<(String, Option<Value>)>,
    pub(crate) require_client_approval: bool,
    pub interactive_session_file: Option<PathBuf>,
}

impl PermissionChecker {
    pub fn new(
        mode: ApprovalMode,
        layers: Option<&[PermissionsLayer]>,
        project_dir: Option<PathBuf>,
    ) -> Self {
        let parsed: Result<Vec<_>, _> = layers
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(index, layer)| Self::parse_layer(layer, index + 1))
            .collect();
        let (merged_rules, validation_error) = match parsed {
            Ok(configs) if configs.is_empty() => (None, None),
            Ok(configs) => (Some(super::rules::merge_configs(&configs)), None),
            Err(error) => (None, Some(error)),
        };
        Self {
            validation_error,
            mode,
            always_allowed: HashSet::new(),
            merged_rules,
            project_dir,
            approved_actions: Vec::new(),
            require_client_approval: false,
            interactive_session_file: None,
        }
    }

    fn parse_layer(
        layer: &PermissionsLayer,
        layer_index: usize,
    ) -> Result<PermissionConfig, String> {
        let parse = |list: &str, rules: &[String]| -> Result<Vec<PermissionRule>, String> {
            let mut out = Vec::new();
            for (index, raw) in rules.iter().enumerate() {
                match parse_rule_checked(raw).map_err(|reason| format!("Invalid permission configuration: layer {layer_index} {list}[{index}]: {reason}"))? {
                    ParsedRule::One(r) => out.push(r),
                    ParsedRule::Many(rs) => out.extend(rs),
                }
            }
            Ok(out)
        };
        Ok(PermissionConfig {
            allow: parse("allow", &layer.allow)?,
            deny: parse("deny", &layer.deny)?,
            ask: parse("ask", &layer.ask)?,
        })
    }

    pub fn validation_error(&self) -> Option<&str> {
        self.validation_error.as_deref()
    }

    pub fn check(&self, tool_name: &str, args: Option<&Value>) -> PermissionDecision {
        if let Some(error) = &self.validation_error {
            return PermissionDecision {
                decision: Decision::Deny,
                reason: Some(error.clone()),
            };
        }
        if matches!(self.mode, ApprovalMode::Yolo) {
            return PermissionDecision {
                decision: Decision::Allow,
                reason: None,
            };
        }

        if let Some(rules) = &self.merged_rules {
            match evaluate_rules(rules, tool_name, args) {
                Some(RuleDecision::Deny) => {
                    return PermissionDecision {
                        decision: Decision::Deny,
                        reason: Some(self.rule_reason(tool_name, RuleDecision::Deny)),
                    };
                }
                Some(RuleDecision::Ask) => {
                    return PermissionDecision {
                        decision: Decision::Ask,
                        reason: Some(self.rule_reason(tool_name, RuleDecision::Ask)),
                    };
                }
                Some(RuleDecision::Allow) => {
                    return PermissionDecision {
                        decision: Decision::Allow,
                        reason: None,
                    };
                }
                None => {}
            }
        }

        let dir_downgrade = self.should_downgrade(tool_name, args);

        if self.always_allowed.contains(tool_name) {
            if dir_downgrade {
                return PermissionDecision {
                    decision: Decision::Ask,
                    reason: Some(format!(
                        "{tool_name} targets path outside project directory"
                    )),
                };
            }
            return PermissionDecision {
                decision: Decision::Allow,
                reason: None,
            };
        }

        let category = TOOL_CATEGORIES
            .get(tool_name)
            .copied()
            .unwrap_or(ToolCategory::Execute);
        let matrix = mode_matrix(self.mode);
        let mut decision = lookup_matrix(&matrix, category);
        if dir_downgrade && decision == Decision::Allow {
            decision = Decision::Ask;
        }

        if decision == Decision::Allow {
            return PermissionDecision {
                decision: Decision::Allow,
                reason: None,
            };
        }
        let reason = format!(
            "{tool_name} ({}) requires approval in {} mode",
            category.name(),
            self.mode.as_str()
        );
        PermissionDecision {
            decision,
            reason: Some(reason),
        }
    }

    pub fn allow_always(&mut self, tool_name: &str) {
        self.always_allowed.insert(tool_name.to_string());
    }

    /// Interactive decisions preserve deny rules and add a floor above allows.
    /// Only explicit yolo configuration disables the built-in floor.
    pub fn check_interactive(&self, tool_name: &str, args: Option<&Value>) -> PermissionDecision {
        if self.mode == ApprovalMode::Plan
            && !matches!(
                TOOL_CATEGORIES.get(tool_name),
                Some(ToolCategory::Read | ToolCategory::Network)
            )
        {
            return PermissionDecision {
                decision: Decision::Deny,
                reason: Some("Plan mode denies mutation and execution".into()),
            };
        }
        let mut result = self.check(tool_name, args);
        if result.decision == Decision::Deny
            || (self.mode == ApprovalMode::Yolo && !self.require_client_approval)
        {
            return result;
        }
        let category = super::interactive::classify(tool_name, args);
        if super::interactive::requires_approval(category) {
            result = PermissionDecision {
                decision: Decision::Ask,
                reason: Some(format!("Built-in {category:?} policy: scope is the exact tool arguments; shell affected paths may be unknown")),
            };
        }
        if self.require_client_approval && result.decision == Decision::Allow {
            result = PermissionDecision {
                decision: Decision::Ask,
                reason: Some("Client approval required".into()),
            };
        }
        if result.decision == Decision::Ask
            && self
                .approved_actions
                .iter()
                .any(|(tool, _)| tool == tool_name)
        {
            result.decision = Decision::Allow;
        }
        result
    }

    pub fn approve_action(&mut self, tool_name: &str, args: Option<&Value>) {
        if !self
            .approved_actions
            .iter()
            .any(|(tool, _)| tool == tool_name)
        {
            self.approved_actions
                .push((tool_name.to_owned(), args.cloned()));
        }
    }

    pub fn has_action_approval(&self, tool_name: &str, _args: Option<&Value>) -> bool {
        self.approved_actions
            .iter()
            .any(|(tool, _)| tool == tool_name)
    }

    pub fn revoke_action_approval(&mut self, tool_name: &str, _args: Option<&Value>) {
        self.approved_actions.retain(|(tool, _)| tool != tool_name);
    }

    /// Stable rule reference without persisting patterns that may contain secrets.
    pub fn interactive_rule_id(&self, tool_name: &str, args: Option<&Value>) -> String {
        if self.mode == ApprovalMode::Plan
            && !matches!(
                TOOL_CATEGORIES.get(tool_name),
                Some(ToolCategory::Read | ToolCategory::Network)
            )
        {
            return "mode:plan".into();
        }
        if self.mode == ApprovalMode::Yolo {
            return "mode:yolo".into();
        }
        if let Some(rules) = &self.merged_rules {
            if let Some(index) = rules
                .deny
                .iter()
                .position(|rule| super::rules::match_rule(rule, tool_name, args))
            {
                return format!("configured:deny:{index}");
            }
        }
        if self.check(tool_name, args).decision == Decision::Deny {
            return format!("mode:{}", self.mode.as_str());
        }
        let category = super::interactive::classify(tool_name, args);
        if super::interactive::requires_approval(category) {
            return format!("builtin:{category:?}");
        }
        if let Some(rules) = &self.merged_rules {
            for (kind, entries) in [("ask", &rules.ask), ("allow", &rules.allow)] {
                if let Some(index) = entries
                    .iter()
                    .position(|rule| super::rules::match_rule(rule, tool_name, args))
                {
                    return format!("configured:{kind}:{index}");
                }
            }
        }
        format!("mode:{}", self.mode.as_str())
    }

    fn should_downgrade(&self, tool_name: &str, args: Option<&Value>) -> bool {
        let project_dir = match &self.project_dir {
            Some(p) => p,
            None => return false,
        };
        if !PATH_ARG_TOOLS.contains(&tool_name) {
            return false;
        }
        let path_arg = match tool_name {
            "read_file" | "write_file" | "edit_file" => "file_path",
            "glob" | "grep" => "path",
            _ => return false,
        };
        let path = match args.and_then(|a| a.get(path_arg)).and_then(|v| v.as_str()) {
            Some(p) => p,
            None => return false,
        };
        !is_inside_project(project_dir, path)
    }

    fn rule_reason(&self, tool_name: &str, decision: RuleDecision) -> String {
        match decision {
            RuleDecision::Deny => format!("{tool_name} blocked by deny rule"),
            RuleDecision::Ask => format!("{tool_name} requires confirmation (ask rule)"),
            RuleDecision::Allow => String::new(),
        }
    }
}

fn is_inside_project(project_dir: &PathBuf, file_path: &str) -> bool {
    let raw = PathBuf::from(file_path);
    let absolute = if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&raw))
            .unwrap_or(raw)
    };
    let resolved = std::fs::canonicalize(&absolute).unwrap_or(absolute);
    let project_resolved =
        std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.clone());
    resolved.starts_with(&project_resolved)
}
