//! The models an agent may be started on: agy's tiers and display names over the session's own.

use maho_ai::{agy_tool_wire::uses_agy_tools, types::Model};
use maho_ext_api::ExtensionContext;

#[derive(Clone, Debug, Default)]
pub struct Models {
    models: Vec<Model>,
    provider: String,
}

pub fn full_name(model: &Model) -> String {
    format!("{}/{}", model.provider, model.id)
}

impl Models {
    pub fn of(ctx: &ExtensionContext) -> Self {
        Self {
            models: ctx.model_registry.get_available(),
            provider: ctx
                .model
                .as_ref()
                .map(|model| model.provider.clone())
                .unwrap_or_default(),
        }
    }

    pub fn all(&self) -> &[Model] {
        &self.models
    }

    /// The models of the session's own provider.
    pub fn own(&self) -> impl Iterator<Item = &Model> {
        self.models
            .iter()
            .filter(|model| model.provider == self.provider)
    }

    pub fn display(&self, name: &str) -> String {
        self.models
            .iter()
            .find(|model| full_name(model) == name)
            .map(|model| model.name.clone())
            .unwrap_or_default()
    }

    /// The model an id, a display name or `provider/id` stands for, the session's provider first.
    pub fn find(&self, wanted: &str) -> Option<String> {
        self.models
            .iter()
            .filter(|model| {
                model.id == wanted || model.name == wanted || full_name(model) == wanted
            })
            .min_by_key(|model| model.provider != self.provider)
            .map(full_name)
    }

    /// What an agent's `Model` selects: `None` is the caller's own model, which also stands in
    /// for a tier this provider has no model of.
    pub fn select(&self, wanted: Option<&str>) -> Result<Option<String>, String> {
        let wanted = wanted.unwrap_or_default();
        let tier = |fits: fn(&str) -> bool| {
            self.own()
                .filter(|model| uses_agy_tools(&model.id))
                .filter(|model| fits(&model.id.to_lowercase()))
                .max_by(|a, b| a.id.cmp(&b.id))
                .map(full_name)
        };
        Ok(match wanted {
            "" | "inherit" => None,
            "flash_lite" => tier(|id| id.contains("flash-lite")),
            "flash" => tier(|id| id.contains("flash") && !id.contains("lite")),
            "pro" => tier(|id| id.contains("-pro")),
            _ => Some(self.find(wanted).ok_or_else(|| {
                format!(
                    "invalid model {wanted:?} (valid choices: {})",
                    self.choices().join(", ")
                )
            })?),
        })
    }

    /// The values the `Model` parameter offers.
    pub fn choices(&self) -> Vec<String> {
        let mut choices: Vec<String> = ["inherit", "flash_lite", "flash", "pro"]
            .map(str::to_owned)
            .to_vec();
        for model in self.own() {
            if !choices.contains(&model.name) {
                choices.push(model.name.clone());
            }
        }
        choices
    }
}
