//! Registration, validated definitions and implementation lookup.

use rig_core::completion::request::ToolDefinition;
use std::collections::BTreeMap;

use super::Tool;

#[derive(Debug, thiserror::Error)]
pub enum ToolRegistrationError {
    #[error("tool name must not be blank or contain surrounding whitespace")]
    InvalidName,
    #[error("tool name '{0}' is reserved for structured submission")]
    ReservedName(String),
    #[error("tool '{0}' is already registered")]
    Duplicate(String),
    #[error("invalid tool argument schema: {0}")]
    Schema(String),
}

pub(super) fn validate_name(name: &str) -> Result<(), ToolRegistrationError> {
    if name.trim().is_empty() || name.trim() != name {
        return Err(ToolRegistrationError::InvalidName);
    }
    if name == crate::inference::provider::SUBMIT_TOOL_NAME {
        return Err(ToolRegistrationError::ReservedName(name.into()));
    }
    Ok(())
}

struct RegisteredTool<'a> {
    definition: ToolDefinition,
    tool: Instance<'a>,
}

enum Instance<'a> {
    Local(Box<dyn Tool + 'a>),
    Shared(SharedInstance),
}

impl<'a> Instance<'a> {
    fn as_mut(&mut self) -> &mut (dyn Tool + 'a) {
        match self {
            Self::Local(tool) => tool.as_mut(),
            Self::Shared(tool) => tool,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SharedInstance {
    definition: ToolDefinition,
    pub(crate) tool: std::sync::Arc<tokio::sync::Mutex<Box<dyn Tool>>>,
}

#[async_trait::async_trait]
impl Tool for SharedInstance {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    async fn call(
        &mut self,
        args: serde_json::Value,
        ctx: &super::ToolContext<'_>,
    ) -> super::ToolResult<crate::tools::ToolOutcome> {
        self.tool.lock().await.call(args, ctx).await
    }
    async fn on_resume(
        &mut self,
        request: serde_json::Value,
        answer: serde_json::Value,
        ctx: &super::ToolContext<'_>,
    ) -> super::ToolResult {
        self.tool.lock().await.on_resume(request, answer, ctx).await
    }
}

impl ToolRegistry<'static> {
    /// Share an owned registration with an invocation that can outlive this registry.
    /// Concurrent calls to one mutable tool retain its original serialized semantics.
    pub fn owned_instance(&mut self, name: &str) -> Option<Box<dyn Tool>> {
        self.shared_instance(name)
            .map(|instance| Box::new(instance) as Box<dyn Tool>)
    }

    pub(crate) fn shared_instance(&mut self, name: &str) -> Option<SharedInstance> {
        let (key, mut entry) = self.tools.remove_entry(name)?;
        let shared = match entry.tool {
            Instance::Local(tool) => SharedInstance {
                definition: entry.definition.clone(),
                tool: std::sync::Arc::new(tokio::sync::Mutex::new(tool)),
            },
            Instance::Shared(tool) => tool,
        };
        entry.tool = Instance::Shared(shared.clone());
        self.tools.insert(key, entry);
        Some(shared)
    }
}

/// Registration only. The execution layer resolves proposed calls, checks
/// admission, and invokes the selected tool. An empty registry stays empty.
#[derive(Default)]
pub struct ToolRegistry<'a> {
    tools: BTreeMap<String, RegisteredTool<'a>>,
}

impl<'a> ToolRegistry<'a> {
    pub fn register<M>(
        &mut self,
        tool: impl super::IntoTool<M, Tool: 'a>,
    ) -> Result<(), ToolRegistrationError> {
        let tool = tool.into_tool()?;
        let definition = tool.definition().clone();
        validate_name(&definition.name)?;
        if self.tools.contains_key(definition.name.as_str()) {
            return Err(ToolRegistrationError::Duplicate(
                definition.name.to_string(),
            ));
        }
        jsonschema::validator_for(&definition.parameters)
            .map_err(|error| ToolRegistrationError::Schema(error.to_string()))?;
        self.tools.insert(
            definition.name.to_string(),
            RegisteredTool {
                definition,
                tool: Instance::Local(Box::new(tool)),
            },
        );
        Ok(())
    }

    pub(crate) fn extend(&mut self, other: Self) -> Result<(), ToolRegistrationError> {
        for (name, entry) in other.tools {
            if self.tools.contains_key(&name) {
                return Err(ToolRegistrationError::Duplicate(name));
            }
            self.tools.insert(name, entry);
        }
        Ok(())
    }

    pub fn definitions(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.tools.values().map(|entry| &entry.definition)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut (dyn Tool + 'a)> {
        match self.tools.get_mut(name) {
            Some(entry) => Some(entry.tool.as_mut()),
            None => None,
        }
    }

    pub(crate) fn locked(&mut self) -> BTreeMap<String, tokio::sync::Mutex<&mut (dyn Tool + 'a)>> {
        self.tools
            .iter_mut()
            .map(|(name, entry)| (name.clone(), tokio::sync::Mutex::new(entry.tool.as_mut())))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}
