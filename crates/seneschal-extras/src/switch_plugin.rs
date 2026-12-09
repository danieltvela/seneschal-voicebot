use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::warn;

use seneschal_common::events::PluginSwitchEvent;
use seneschal_common::tools::Tool;
use seneschal_plugins::PluginManager;

pub struct SwitchPluginTool {
    manager: PluginManager,
    event_tx: Arc<mpsc::Sender<PluginSwitchEvent>>,
}

impl SwitchPluginTool {
    pub fn new(manager: PluginManager, event_tx: mpsc::Sender<PluginSwitchEvent>) -> Self {
        Self {
            manager,
            event_tx: Arc::new(event_tx),
        }
    }
}

#[async_trait]
impl Tool for SwitchPluginTool {
    fn name(&self) -> &str {
        "switch_plugin"
    }

    fn description(&self) -> &str {
        "Activa o cambia el plugin activo. Los plugins disponibles son: "
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "plugin_name": {
                    "type": "string",
                    "description": "Nombre del plugin a activar"
                }
            },
            "required": ["plugin_name"]
        })
    }

    async fn run(&self, args: &str) -> String {
        let plugin_name = serde_json::from_str::<serde_json::Value>(args)
            .ok()
            .and_then(|v| v["plugin_name"].as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| args.trim().to_string());

        let available = self.manager.list_available();

        if available.is_empty() {
            return "No hay plugins disponibles instalados.".to_string();
        }

        if !available.contains(&plugin_name) {
            let list = available.join(", ");
            return format!(
                "Plugin '{}' no encontrado. Plugins disponibles: {}",
                plugin_name, list
            );
        }

        if matches!(
            plugin_name.as_str(),
            "off" | "none" | "deactivate" | "desactivar"
        ) {
            if self
                .event_tx
                .try_send(PluginSwitchEvent::Deactivate)
                .is_err()
            {
                return "No se pudo solicitar la desactivación.".to_string();
            }
            return "Desactivación solicitada; se aplicará entre turnos.".to_string();
        }

        let current = self.manager.get_active();
        if current.as_deref() == Some(plugin_name.as_str()) {
            return format!("Plugin '{}' ya está activo.", plugin_name);
        }

        let Some(manifest) = self.manager.get_manifest(&plugin_name) else {
            return format!("Plugin '{}' no encontrado.", plugin_name);
        };
        if let Err(error) = seneschal_plugins::validate_for_activation(&manifest) {
            return format!("Plugin '{}' rechazado: {error}", plugin_name);
        }

        if self
            .event_tx
            .try_send(PluginSwitchEvent::Activate {
                plugin_id: plugin_name.clone(),
            })
            .is_err()
        {
            warn!("Failed to send plugin switch event — channel full");
            return "No se pudo solicitar el cambio de plugin; reinténtalo.".to_string();
        }

        format!(
            "Cambio a '{}' solicitado. Se aplicará entre turnos; confirma el resultado con get_conversation_mode o una consulta posterior.",
            plugin_name
        )
    }
}
