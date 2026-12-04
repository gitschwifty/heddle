//! Tool registry: register / lookup / dispatch by name with JSON args.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use once_cell::sync::OnceCell;
use serde_json::{
    value::{to_raw_value, RawValue},
    Value,
};

use super::string_distance::find_closest;
use super::types::{ExecOptions, HeddleTool};
use crate::types::{ToolCallKind, ToolDefinition, ToolFunction};

/// Immutable effective schema list. Filters may change order or contents;
/// the serialized form always describes precisely the list used for dispatch.
pub struct PreparedTools {
    definitions: Vec<ToolDefinition>,
    json: OnceCell<Box<RawValue>>,
}

impl PreparedTools {
    pub(crate) fn new(definitions: Vec<ToolDefinition>) -> Self {
        Self {
            definitions,
            json: OnceCell::new(),
        }
    }

    pub fn as_slice(&self) -> &[ToolDefinition] {
        &self.definitions
    }

    pub fn json(&self) -> serde_json::Result<&RawValue> {
        self.json
            .get_or_try_init(|| to_raw_value(&self.definitions))
            .map(Box::as_ref)
    }
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: Arc<HashMap<String, Arc<dyn HeddleTool>>>,
    prepared: Arc<OnceCell<Arc<PreparedTools>>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn HeddleTool>) -> Result<()> {
        let name = tool.name().to_string();
        if self.tools.contains_key(&name) {
            return Err(anyhow!("Tool {name:?} already registered"));
        }
        Arc::make_mut(&mut self.tools).insert(name, tool);
        self.prepared = Arc::default();
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn HeddleTool>> {
        self.tools.get(name).cloned()
    }

    pub fn all(&self) -> Vec<Arc<dyn HeddleTool>> {
        self.tools.values().cloned().collect()
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort();
        names
    }

    /// OpenAI-format tool definitions for the API.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.prepared_definitions().as_slice().to_vec()
    }

    pub fn prepared_definitions(&self) -> Arc<PreparedTools> {
        self.prepared
            .get_or_init(|| {
                // The provider prompt includes tool order as well as each schema.
                let mut tools: Vec<_> = self.tools.values().collect();
                tools.sort_unstable_by(|left, right| left.name().cmp(right.name()));
                let definitions = tools
                    .into_iter()
                    .map(|t| ToolDefinition {
                        kind: ToolCallKind::Function,
                        function: ToolFunction {
                            name: t.name().to_string(),
                            description: t.description().to_string(),
                            parameters: t.parameters(),
                        },
                    })
                    .collect();
                Arc::new(PreparedTools::new(definitions))
            })
            .clone()
    }

    pub fn subset(&self, names: &[String]) -> ToolRegistry {
        let mut sub = ToolRegistry::new();
        for n in names {
            if let Some(t) = self.tools.get(n) {
                let _ = sub.register(t.clone());
            }
        }
        sub
    }

    pub async fn execute(&self, name: &str, args_json: &str, options: ExecOptions) -> String {
        let tool = match self.tools.get(name) {
            Some(t) => t.clone(),
            None => {
                let available: Vec<String> = self.tools.keys().cloned().collect();
                let suggestion = find_closest(name, &available, 3);
                let available_str = available.join(", ");
                return match suggestion {
                    Some(s) => format!(
                        "Error: Tool {name:?} is not enabled for this session. Did you mean {s:?}? Available tools: {available_str}"
                    ),
                    None => format!(
                        "Error: Tool {name:?} is not enabled for this session. Available tools: {available_str}"
                    ),
                };
            }
        };

        let parsed: Value = match serde_json::from_str(args_json) {
            Ok(v) => v,
            Err(_) => return format!("Error: Invalid JSON arguments: {args_json}"),
        };

        tool.execute(parsed, options).await
    }
}
